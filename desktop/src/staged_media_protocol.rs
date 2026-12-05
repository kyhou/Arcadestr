//! Local playback of media staged in a draft, before it is uploaded.
//!
//! The webview only knows a staged file by its opaque id, never by its
//! location, so it can't point a `<video>` at it. This protocol serves a
//! staged file at `arcadestr-media://localhost/staged/<id>` instead: only the
//! active publisher's entries, only while the file is still exactly the one
//! that was staged, only media types a Store Page may hold, and in byte
//! ranges so a long trailer is never read into memory whole.

use std::io::SeekFrom;

use tauri::http::{header, Method, Request, Response, StatusCode};
use tauri::Manager;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use uuid::Uuid;

use crate::blossom_commands::BlossomManagedState;
use crate::blossom_staged_media::file_unchanged;

pub const STAGED_MEDIA_SCHEME: &str = "arcadestr-media";

/// Most bytes one response carries; players ask for the rest as they go.
const MAX_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

/// The address the webview loads a staged file from. Windows and Android
/// webviews reach custom schemes through `http://<scheme>.localhost`.
pub fn staged_media_url(staged_id: &str) -> String {
    if cfg!(any(windows, target_os = "android")) {
        format!("http://{STAGED_MEDIA_SCHEME}.localhost/staged/{staged_id}")
    } else {
        format!("{STAGED_MEDIA_SCHEME}://localhost/staged/{staged_id}")
    }
}

/// The staged id in a request path: exactly `/staged/<uuid>`.
pub(crate) fn parse_staged_path(path: &str) -> Option<Uuid> {
    let id = path.strip_prefix("/staged/")?;
    if id.contains('/') {
        return None;
    }
    Uuid::parse_str(id).ok()
}

/// Staged media the protocol serves: what a Store Page may hold.
pub(crate) fn servable_mime(mime: &str) -> bool {
    matches!(
        mime,
        "video/mp4" | "video/webm" | "image/png" | "image/jpeg" | "image/webp"
    )
}

/// The byte range to send, inclusive, from a `Range` header and the file
/// length. `None` without a header; `Err` for a range that can't be served.
/// Only single `bytes=` ranges are supported, as media players send.
pub(crate) fn parse_range(header: Option<&str>, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(header) = header else {
        return Ok(None);
    };
    let spec = header.trim().strip_prefix("bytes=").ok_or(())?;
    if spec.contains(',') || len == 0 {
        return Err(());
    }
    let (start, end) = spec.split_once('-').ok_or(())?;
    let (start, end) = match (start.trim(), end.trim()) {
        ("", "") => return Err(()),
        // The last `n` bytes.
        ("", suffix) => {
            let suffix = suffix.parse::<u64>().map_err(|_| ())?;
            if suffix == 0 {
                return Err(());
            }
            (len.saturating_sub(suffix), len - 1)
        }
        (start, "") => (start.parse::<u64>().map_err(|_| ())?, len - 1),
        (start, end) => (
            start.parse::<u64>().map_err(|_| ())?,
            end.parse::<u64>().map_err(|_| ())?.min(len - 1),
        ),
    };
    if start > end || start >= len {
        return Err(());
    }
    Ok(Some((start, end)))
}

/// The range a response actually carries: what was asked, at most one chunk.
/// A request without a range gets the start of the file.
pub(crate) fn response_range(requested: Option<(u64, u64)>, len: u64) -> (u64, u64) {
    let (start, end) = requested.unwrap_or((0, len.saturating_sub(1)));
    (start, end.min(start.saturating_add(MAX_CHUNK_BYTES - 1)))
}

/// Origins of this app's own pages, the only ones allowed to read frames.
pub(crate) fn allowed_origin(origin: &str) -> bool {
    let app = matches!(
        origin,
        "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
    );
    // The development server, in debug builds only.
    let dev = cfg!(debug_assertions)
        && (origin.starts_with("http://localhost:") || origin.starts_with("http://127.0.0.1:"));
    app || dev
}

fn status(code: StatusCode) -> Response<Vec<u8>> {
    let mut response = Response::new(Vec::new());
    *response.status_mut() = code;
    response
}

fn with_common_headers(mut response: Response<Vec<u8>>, origin: Option<&str>) -> Response<Vec<u8>> {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static header"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        "nosniff".parse().expect("static header"),
    );
    if let Some(origin) = origin.filter(|origin| allowed_origin(origin)) {
        if let Ok(value) = origin.parse() {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
            headers.insert(header::VARY, "Origin".parse().expect("static header"));
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "Range".parse().expect("static header"),
            );
            headers.insert(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                "Content-Range, Content-Length, Accept-Ranges"
                    .parse()
                    .expect("static header"),
            );
        }
    }
    response
}

/// Answer one request for a staged file.
pub async fn serve(app: &tauri::AppHandle, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let response = serve_inner(app, request).await;
    with_common_headers(response, origin.as_deref())
}

async fn serve_inner(app: &tauri::AppHandle, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let Some(state) = app.try_state::<BlossomManagedState>() else {
        return status(StatusCode::SERVICE_UNAVAILABLE);
    };
    serve_staged(&state, request).await
}

/// Answer a request from the staged media of `state`'s active publisher.
pub(crate) async fn serve_staged(
    state: &BlossomManagedState,
    request: &Request<Vec<u8>>,
) -> Response<Vec<u8>> {
    if request.method() == Method::OPTIONS {
        return status(StatusCode::NO_CONTENT);
    }
    let head = request.method() == Method::HEAD;
    if request.method() != Method::GET && !head {
        return status(StatusCode::METHOD_NOT_ALLOWED);
    }
    let Some(staged_id) = parse_staged_path(request.uri().path()) else {
        return status(StatusCode::NOT_FOUND);
    };
    // Only the signed-in publisher's own drafts; another account's entry
    // reads as missing.
    let Ok(publisher) = state.upload_service.current_publisher().await else {
        return status(StatusCode::FORBIDDEN);
    };
    let Ok(record) = state.staged.get(staged_id, &publisher.to_hex()).await else {
        return status(StatusCode::NOT_FOUND);
    };
    if !servable_mime(&record.mime_type) {
        return status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let Ok(mut file) = tokio::fs::File::open(&record.path).await else {
        return status(StatusCode::GONE);
    };
    let Ok(metadata) = file.metadata().await else {
        return status(StatusCode::GONE);
    };
    // A moved, replaced or edited file is never served in its place.
    if !metadata.is_file() || !file_unchanged(&record, metadata.len(), metadata.modified().ok()) {
        return status(StatusCode::GONE);
    }
    let len = metadata.len();
    let range_header = request
        .headers()
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let requested = match parse_range(range_header, len) {
        Ok(requested) => requested,
        Err(()) => {
            let mut response = status(StatusCode::RANGE_NOT_SATISFIABLE);
            if let Ok(value) = format!("bytes */{len}").parse() {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return response;
        }
    };
    let partial = requested.is_some() || len > MAX_CHUNK_BYTES;
    let (start, end) = if len == 0 {
        (0, 0)
    } else {
        response_range(requested, len)
    };
    let count = if len == 0 { 0 } else { end - start + 1 };
    let mut body = Vec::new();
    if !head && count > 0 {
        let Ok(capacity) = usize::try_from(count) else {
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        };
        body = vec![0; capacity];
        if file.seek(SeekFrom::Start(start)).await.is_err()
            || file.read_exact(&mut body).await.is_err()
        {
            return status(StatusCode::GONE);
        }
    }
    let mut response = Response::new(body);
    *response.status_mut() = if partial && len > 0 {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let headers = response.headers_mut();
    if let Ok(value) = record.mime_type.parse() {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(
        header::ACCEPT_RANGES,
        "bytes".parse().expect("static header"),
    );
    if let Ok(value) = count.to_string().parse() {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if partial && len > 0 {
        if let Ok(value) = format!("bytes {start}-{end}/{len}").parse() {
            headers.insert(header::CONTENT_RANGE, value);
        }
    }
    response
}

/// Let pages read frames from this scheme (for posters). WebKitGTK treats a
/// custom scheme as opaque to CORS unless told otherwise.
#[cfg(target_os = "linux")]
pub fn enable_cors_for_webview(webview: &tauri::Webview) {
    let _ = webview.with_webview(|platform| {
        use webkit2gtk::{SecurityManagerExt, WebContextExt, WebViewExt};
        if let Some(manager) = platform
            .inner()
            .context()
            .and_then(|context| context.security_manager())
        {
            manager.register_uri_scheme_as_cors_enabled(STAGED_MEDIA_SCHEME);
        }
    });
}

#[cfg(not(target_os = "linux"))]
pub fn enable_cors_for_webview(_webview: &tauri::Webview) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blossom_commands::DesktopBlossomAccountProvider;
    use crate::blossom_settings::BlossomServerSettingsRepository;
    use crate::blossom_staged_media::BlossomStagedMediaRepository;
    use crate::blossom_upload::{BlossomAccountProvider, BlossomUploadService};
    use arcadestr_core::auth::AuthState;
    use arcadestr_core::nip46::AppSignerState;
    use nostr::Keys;
    use std::sync::Arc;
    use tokio::sync::Mutex as AsyncMutex;

    struct Fixture {
        directory: tempfile::TempDir,
        auth: Arc<AsyncMutex<AuthState>>,
        state: BlossomManagedState,
    }

    async fn fixture(keys: &Keys) -> Fixture {
        let directory = tempfile::tempdir().expect("temporary directory");
        let database = Arc::new(
            arcadestr_core::storage::Database::new(&directory.path().join("staged.db"))
                .await
                .expect("database"),
        );
        let auth = Arc::new(AsyncMutex::new(AuthState::new()));
        auth.lock()
            .await
            .connect_with_key(&keys.secret_key().to_secret_hex())
            .expect("connect account");
        let provider: Arc<dyn BlossomAccountProvider> =
            Arc::new(DesktopBlossomAccountProvider::new(
                auth.clone(),
                Arc::new(AsyncMutex::new(AppSignerState::new())),
            ));
        let state = BlossomManagedState::new(
            Arc::new(BlossomUploadService::new(
                provider.clone(),
                crate::blossom_upload::BlossomUploadConfig::default(),
            )),
            Arc::new(BlossomServerSettingsRepository::development_loopback(
                database.clone(),
                provider,
            )),
            Arc::new(BlossomStagedMediaRepository::new(database)),
        );
        Fixture {
            directory,
            auth,
            state,
        }
    }

    /// Stage a file with `bytes` for the publisher; its staged id.
    async fn stage(fixture: &Fixture, keys: &Keys, name: &str, mime: &str, bytes: &[u8]) -> Uuid {
        let path = fixture.directory.path().join(name);
        tokio::fs::write(&path, bytes).await.expect("write");
        let modified = tokio::fs::metadata(&path)
            .await
            .expect("metadata")
            .modified()
            .ok();
        fixture
            .state
            .staged
            .insert(
                &keys.public_key().to_hex(),
                &path,
                name,
                mime,
                bytes.len() as u64,
                modified,
            )
            .await
            .expect("staged")
            .staged_id
    }

    fn get(id: Uuid, range: Option<&str>) -> Request<Vec<u8>> {
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(format!("{STAGED_MEDIA_SCHEME}://localhost/staged/{id}"));
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        builder.body(Vec::new()).expect("request")
    }

    #[tokio::test]
    async fn a_staged_video_is_served_in_ranges() {
        let keys = Keys::generate();
        let fixture = fixture(&keys).await;
        let bytes = (0..=255u8).collect::<Vec<_>>();
        let id = stage(&fixture, &keys, "trailer.mp4", "video/mp4", &bytes).await;

        let response = serve_staged(&fixture.state, &get(id, Some("bytes=10-19"))).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.body(), &bytes[10..20]);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 10-19/256");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");

        let whole = serve_staged(&fixture.state, &get(id, None)).await;
        assert_eq!(whole.status(), StatusCode::OK);
        assert_eq!(whole.body(), &bytes);

        let unsatisfiable = serve_staged(&fixture.state, &get(id, Some("bytes=900-"))).await;
        assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            unsatisfiable.headers()[header::CONTENT_RANGE],
            "bytes */256"
        );
    }

    #[tokio::test]
    async fn another_accounts_staged_file_reads_as_missing() {
        let alice = Keys::generate();
        let fixture = fixture(&alice).await;
        let id = stage(&fixture, &alice, "trailer.webm", "video/webm", b"webm").await;
        assert_eq!(
            serve_staged(&fixture.state, &get(id, None)).await.status(),
            StatusCode::OK
        );

        // Switching accounts hides alice's drafts.
        let mallory = Keys::generate();
        fixture
            .auth
            .lock()
            .await
            .connect_with_key(&mallory.secret_key().to_secret_hex())
            .expect("switch account");
        assert_eq!(
            serve_staged(&fixture.state, &get(id, None)).await.status(),
            StatusCode::NOT_FOUND
        );

        // Signed out, nothing is served at all.
        fixture.auth.lock().await.disconnect();
        assert_eq!(
            serve_staged(&fixture.state, &get(id, None)).await.status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn a_changed_or_removed_file_is_never_served_in_its_place() {
        let keys = Keys::generate();
        let fixture = fixture(&keys).await;
        let id = stage(&fixture, &keys, "trailer.mp4", "video/mp4", b"original").await;
        let path = fixture.directory.path().join("trailer.mp4");
        tokio::fs::write(&path, b"replaced with something else")
            .await
            .expect("replace");
        assert_eq!(
            serve_staged(&fixture.state, &get(id, None)).await.status(),
            StatusCode::GONE
        );
        tokio::fs::remove_file(&path).await.expect("remove");
        assert_eq!(
            serve_staged(&fixture.state, &get(id, None)).await.status(),
            StatusCode::GONE
        );
    }

    #[tokio::test]
    async fn only_media_types_and_known_paths_are_served() {
        let keys = Keys::generate();
        let fixture = fixture(&keys).await;
        let html = stage(&fixture, &keys, "page.html", "text/html", b"<script>").await;
        assert_eq!(
            serve_staged(&fixture.state, &get(html, None))
                .await
                .status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            serve_staged(&fixture.state, &get(Uuid::new_v4(), None))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        let post = Request::builder()
            .method(Method::POST)
            .uri(format!("{STAGED_MEDIA_SCHEME}://localhost/staged/{html}"))
            .body(Vec::new())
            .expect("request");
        assert_eq!(
            serve_staged(&fixture.state, &post).await.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[test]
    fn cors_is_granted_only_to_this_apps_pages() {
        let allowed = with_common_headers(status(StatusCode::OK), Some("tauri://localhost"));
        assert_eq!(
            allowed.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "tauri://localhost"
        );
        let denied = with_common_headers(status(StatusCode::OK), Some("https://evil.example"));
        assert!(denied
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
        assert_eq!(denied.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[test]
    fn only_a_bare_staged_id_path_is_served() {
        let id = Uuid::new_v4();
        assert_eq!(parse_staged_path(&format!("/staged/{id}")), Some(id));
        assert_eq!(parse_staged_path(&format!("/staged/{id}/x")), None);
        assert_eq!(parse_staged_path(&format!("/other/{id}")), None);
        assert_eq!(parse_staged_path("/staged/../etc/passwd"), None);
        assert_eq!(parse_staged_path("/staged/"), None);
        assert_eq!(parse_staged_path("/staged/not-a-uuid"), None);
    }

    #[test]
    fn the_address_names_the_staged_id_only() {
        let url = staged_media_url("1234");
        assert!(url.ends_with("/staged/1234"));
        assert!(url.contains(STAGED_MEDIA_SCHEME));
    }

    #[test]
    fn only_store_page_media_types_are_served() {
        assert!(servable_mime("video/mp4"));
        assert!(servable_mime("image/webp"));
        assert!(!servable_mime("text/html"));
        assert!(!servable_mime("image/svg+xml"));
        assert!(!servable_mime("application/octet-stream"));
    }

    #[test]
    fn ranges_are_parsed_as_media_players_send_them() {
        assert_eq!(parse_range(None, 100), Ok(None));
        assert_eq!(parse_range(Some("bytes=0-"), 100), Ok(Some((0, 99))));
        assert_eq!(parse_range(Some("bytes=10-19"), 100), Ok(Some((10, 19))));
        // An end past the file is clamped; a suffix asks for the last bytes.
        assert_eq!(parse_range(Some("bytes=90-500"), 100), Ok(Some((90, 99))));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Ok(Some((90, 99))));
        assert_eq!(parse_range(Some("bytes=-500"), 100), Ok(Some((0, 99))));
    }

    #[test]
    fn malformed_or_unsatisfiable_ranges_are_refused() {
        for header in [
            "bytes=100-",
            "bytes=20-10",
            "bytes=-0",
            "bytes=-",
            "bytes=a-b",
            "bytes=0-1,5-6",
            "items=0-1",
            "0-1",
            "bytes=18446744073709551616-",
        ] {
            assert_eq!(parse_range(Some(header), 100), Err(()), "{header}");
        }
        assert_eq!(parse_range(Some("bytes=0-"), 0), Err(()));
    }

    #[test]
    fn a_response_never_carries_more_than_one_chunk() {
        let big = 10 * MAX_CHUNK_BYTES;
        assert_eq!(response_range(None, big), (0, MAX_CHUNK_BYTES - 1));
        assert_eq!(
            response_range(Some((5, big - 1)), big),
            (5, 5 + MAX_CHUNK_BYTES - 1)
        );
        assert_eq!(response_range(Some((10, 19)), big), (10, 19));
        assert_eq!(response_range(None, 100), (0, 99));
    }

    #[test]
    fn only_this_apps_pages_may_read_frames() {
        assert!(allowed_origin("tauri://localhost"));
        assert!(allowed_origin("http://tauri.localhost"));
        assert!(!allowed_origin("https://evil.example"));
        assert!(!allowed_origin("null"));
        assert!(!allowed_origin("tauri://localhost.evil.example"));
    }
}

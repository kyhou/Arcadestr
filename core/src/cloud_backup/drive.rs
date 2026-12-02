//! Minimal Google Drive v3 client restricted to the hidden `appDataFolder`.

use async_trait::async_trait;
use serde::Deserialize;
use thiserror::Error;
use zeroize::Zeroizing;

use super::envelope::MAX_BACKUP_BYTES;

pub const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
pub const DRIVE_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";
/// Opaque prefix: file names never contain the public key.
pub const BACKUP_FILE_PREFIX: &str = "arc_bk_";
const MAX_LIST_PAGES: usize = 10;
const MAX_FILE_ID_LEN: usize = 256;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DriveError {
    #[error("Google session expired; connect to Google again")]
    Unauthorized,
    #[error("Google Drive request failed ({status}): {message}")]
    Http { status: u16, message: String },
    #[error("Google Drive could not be reached: {0}")]
    Network(String),
    #[error("Google Drive returned an unexpected response")]
    Malformed,
    #[error("Too many files to list all Google backups")]
    IncompleteList,
    #[error("Backup file is too large")]
    TooLarge,
    #[error("Invalid backup file identifier")]
    InvalidFileId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBackup {
    pub id: String,
    pub name: String,
}

/// Storage seam for backups; the Drive client is the production adapter.
#[async_trait]
pub trait BackupStore: Send + Sync {
    async fn list(&self) -> Result<Vec<RemoteBackup>, DriveError>;
    async fn download(&self, file_id: &str) -> Result<Vec<u8>, DriveError>;
    async fn upload(&self, name: &str, contents: &[u8]) -> Result<String, DriveError>;
}

pub fn new_backup_file_name() -> String {
    format!("{BACKUP_FILE_PREFIX}{}.json", uuid::Uuid::new_v4().simple())
}

pub fn is_valid_file_id(file_id: &str) -> bool {
    !file_id.is_empty()
        && file_id.len() <= MAX_FILE_ID_LEN
        && file_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub struct DriveAppDataClient {
    http: reqwest::Client,
    access_token: Zeroizing<String>,
    api_base: String,
    upload_base: String,
}

impl DriveAppDataClient {
    pub fn new(http: reqwest::Client, access_token: &str) -> Self {
        Self::with_base_urls(http, access_token, DRIVE_API_BASE, DRIVE_UPLOAD_BASE)
    }

    pub fn with_base_urls(
        http: reqwest::Client,
        access_token: &str,
        api_base: &str,
        upload_base: &str,
    ) -> Self {
        Self {
            http,
            access_token: Zeroizing::new(access_token.to_string()),
            api_base: api_base.trim_end_matches('/').to_string(),
            upload_base: upload_base.trim_end_matches('/').to_string(),
        }
    }

    async fn checked(response: reqwest::Response) -> Result<reqwest::Response, DriveError> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(DriveError::Unauthorized);
        }
        #[derive(Deserialize)]
        struct ErrorBody {
            error: ErrorDetail,
        }
        #[derive(Deserialize)]
        struct ErrorDetail {
            message: String,
        }
        let message = response
            .json::<ErrorBody>()
            .await
            .map(|body| body.error.message)
            .unwrap_or_else(|_| status.to_string());
        Err(DriveError::Http {
            status: status.as_u16(),
            message,
        })
    }
}

fn network(error: reqwest::Error) -> DriveError {
    DriveError::Network(error.without_url().to_string())
}

#[derive(Deserialize)]
struct FileList {
    #[serde(default)]
    files: Vec<FileEntry>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct FileEntry {
    id: String,
    name: String,
}

#[async_trait]
impl BackupStore for DriveAppDataClient {
    async fn list(&self) -> Result<Vec<RemoteBackup>, DriveError> {
        let query = format!("name contains '{BACKUP_FILE_PREFIX}' and trashed = false");
        let mut backups = Vec::new();
        let mut page_token: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let mut request = self
                .http
                .get(format!("{}/files", self.api_base))
                .bearer_auth(self.access_token.as_str())
                .query(&[
                    ("spaces", "appDataFolder"),
                    ("q", query.as_str()),
                    ("fields", "nextPageToken,files(id,name)"),
                    ("pageSize", "100"),
                ]);
            if let Some(token) = page_token.as_deref() {
                request = request.query(&[("pageToken", token)]);
            }
            let response = Self::checked(request.send().await.map_err(network)?).await?;
            let page: FileList = response.json().await.map_err(|_| DriveError::Malformed)?;
            backups.extend(
                page.files
                    .into_iter()
                    // `contains` is a substring match server-side; enforce the prefix here.
                    .filter(|file| file.name.starts_with(BACKUP_FILE_PREFIX))
                    .filter(|file| is_valid_file_id(&file.id))
                    .map(|file| RemoteBackup {
                        id: file.id,
                        name: file.name,
                    }),
            );
            match page.next_page_token {
                Some(token) if !token.is_empty() => page_token = Some(token),
                _ => return Ok(backups),
            }
        }
        Err(DriveError::IncompleteList)
    }

    async fn download(&self, file_id: &str) -> Result<Vec<u8>, DriveError> {
        if !is_valid_file_id(file_id) {
            return Err(DriveError::InvalidFileId);
        }
        let response = self
            .http
            .get(format!("{}/files/{file_id}", self.api_base))
            .bearer_auth(self.access_token.as_str())
            .query(&[("alt", "media")])
            .send()
            .await
            .map_err(network)?;
        let mut response = Self::checked(response).await?;
        if response
            .content_length()
            .is_some_and(|len| len > MAX_BACKUP_BYTES as u64)
        {
            return Err(DriveError::TooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network)? {
            if body.len() + chunk.len() > MAX_BACKUP_BYTES {
                return Err(DriveError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn upload(&self, name: &str, contents: &[u8]) -> Result<String, DriveError> {
        if contents.len() > MAX_BACKUP_BYTES {
            return Err(DriveError::TooLarge);
        }
        let boundary = format!("arcadestr-{}", uuid::Uuid::new_v4().simple());
        let metadata = serde_json::json!({
            "name": name,
            "parents": ["appDataFolder"],
            "mimeType": "application/json",
        });
        let mut body = Vec::with_capacity(contents.len() + 512);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Type: application/json\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(contents);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let response = self
            .http
            .post(format!("{}/files", self.upload_base))
            .bearer_auth(self.access_token.as_str())
            .query(&[("uploadType", "multipart"), ("fields", "id")])
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
            .map_err(network)?;
        #[derive(Deserialize)]
        struct Created {
            id: String,
        }
        let created: Created = Self::checked(response)
            .await?
            .json()
            .await
            .map_err(|_| DriveError::Malformed)?;
        if !is_valid_file_id(&created.id) {
            return Err(DriveError::Malformed);
        }
        Ok(created.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path, Query},
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::{get, post},
        Router,
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Recorded {
        auth: Vec<String>,
        upload_body: Option<Vec<u8>>,
        upload_type: Option<String>,
    }

    async fn server(status: StatusCode) -> (String, Arc<Mutex<Recorded>>) {
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let r1 = recorded.clone();
        let r2 = recorded.clone();
        let app = Router::new()
            .route(
                "/drive/v3/files",
                get(
                    move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let r = r1.clone();
                        async move {
                            if let Ok(mut rec) = r.lock() {
                                rec.auth.push(
                                    headers
                                        .get("authorization")
                                        .and_then(|v| v.to_str().ok())
                                        .unwrap_or_default()
                                        .to_string(),
                                );
                            }
                            if status != StatusCode::OK {
                                return (status, r#"{"error":{"message":"nope"}}"#.to_string())
                                    .into_response();
                            }
                            assert_eq!(q.get("spaces").map(String::as_str), Some("appDataFolder"));
                            let body = if q.contains_key("pageToken") {
                                r#"{"files":[{"id":"id_3","name":"arc_bk_c.json"}]}"#
                            } else {
                                r#"{"nextPageToken":"p2","files":[
                                {"id":"id_1","name":"arc_bk_a.json"},
                                {"id":"id_2","name":"other_arc_bk_b.json"},
                                {"id":"bad/id","name":"arc_bk_x.json"}
                            ]}"#
                            };
                            body.to_string().into_response()
                        }
                    },
                ),
            )
            .route(
                "/drive/v3/files/:id",
                get(|Path(id): Path<String>| async move {
                    match id.as_str() {
                        "big" => vec![b'x'; MAX_BACKUP_BYTES + 1].into_response(),
                        _ => format!("contents-of-{id}").into_response(),
                    }
                }),
            )
            .route(
                "/upload/drive/v3/files",
                post(move |headers: HeaderMap, body: axum::body::Bytes| {
                    let r = r2.clone();
                    async move {
                        if let Ok(mut rec) = r.lock() {
                            rec.upload_body = Some(body.to_vec());
                            rec.upload_type = headers
                                .get("content-type")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                        }
                        r#"{"id":"new_file_1"}"#
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), recorded)
    }

    fn client(base: &str) -> DriveAppDataClient {
        DriveAppDataClient::with_base_urls(
            reqwest::Client::new(),
            "tok",
            &format!("{base}/drive/v3"),
            &format!("{base}/upload/drive/v3"),
        )
    }

    #[tokio::test]
    async fn list_pages_filters_prefix_and_invalid_ids() {
        let (base, recorded) = server(StatusCode::OK).await;
        let files = client(&base).list().await.expect("list");
        let ids: Vec<_> = files.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["id_1", "id_3"]);
        let rec = recorded.lock().expect("lock");
        assert!(rec.auth.iter().all(|a| a == "Bearer tok"));
        assert_eq!(rec.auth.len(), 2);
    }

    #[tokio::test]
    async fn unauthorized_maps_to_session_expired() {
        let (base, _) = server(StatusCode::UNAUTHORIZED).await;
        assert_eq!(
            client(&base).list().await.err(),
            Some(DriveError::Unauthorized)
        );
        let (base, _) = server(StatusCode::FORBIDDEN).await;
        assert_eq!(
            client(&base).list().await.err(),
            Some(DriveError::Http {
                status: 403,
                message: "nope".into()
            })
        );
    }

    #[tokio::test]
    async fn download_enforces_size_cap_and_id_validation() {
        let (base, _) = server(StatusCode::OK).await;
        let drive = client(&base);
        assert_eq!(drive.download("abc").await.expect("ok"), b"contents-of-abc");
        assert_eq!(
            drive.download("big").await.err(),
            Some(DriveError::TooLarge)
        );
        for bad in ["", "../x", "a/b", "id?alt=json"] {
            assert_eq!(
                drive.download(bad).await.err(),
                Some(DriveError::InvalidFileId)
            );
        }
    }

    #[tokio::test]
    async fn upload_targets_appdata_with_multipart_related() {
        let (base, recorded) = server(StatusCode::OK).await;
        let id = client(&base)
            .upload("arc_bk_test.json", br#"{"format":"x"}"#)
            .await
            .expect("upload");
        assert_eq!(id, "new_file_1");
        let rec = recorded.lock().expect("lock");
        assert!(rec
            .upload_type
            .as_deref()
            .is_some_and(|t| t.starts_with("multipart/related; boundary=")));
        let body = String::from_utf8(rec.upload_body.clone().expect("body")).expect("utf8");
        assert!(body.contains(r#""parents":["appDataFolder"]"#));
        assert!(body.contains(r#""name":"arc_bk_test.json""#));
        assert!(body.contains(r#"{"format":"x"}"#));
    }

    #[test]
    fn backup_file_names_are_opaque() {
        let name = new_backup_file_name();
        assert!(name.starts_with(BACKUP_FILE_PREFIX) && name.ends_with(".json"));
        assert_ne!(name, new_backup_file_name());
    }
}

use dessa::model::{ModelFile, ModelManager, ModelManifest};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

#[derive(Clone, Debug)]
struct Request {
    range: Option<String>,
    if_range: Option<String>,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn full(data: &[u8]) -> Self {
        Self {
            status: 200,
            headers: vec![("ETag", "\"version-one\"".into())],
            body: data.to_vec(),
        }
    }

    fn truncated(data: &[u8], start: usize, length: usize) -> Self {
        let mut headers = vec![
            ("Content-Length", (data.len() - start).to_string()),
            ("ETag", "\"version-one\"".into()),
        ];
        if start > 0 {
            headers.push((
                "Content-Range",
                format!("bytes {start}-{}/{}", data.len() - 1, data.len()),
            ));
        }
        Self {
            status: if start == 0 { 200 } else { 206 },
            headers,
            body: data[start..start + length].to_vec(),
        }
    }

    fn remaining(data: &[u8], start: usize) -> Self {
        Self {
            status: 206,
            headers: vec![
                (
                    "Content-Range",
                    format!("bytes {start}-{}/{}", data.len() - 1, data.len()),
                ),
                ("ETag", "\"version-one\"".into()),
            ],
            body: data[start..].to_vec(),
        }
    }
}

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(handler: impl Fn(usize, &Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/weights.bin", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = handler.clone();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                        let length = stream.read(&mut buffer).await.unwrap();
                        if length == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..length]);
                        assert!(bytes.len() < 16384);
                    }
                    let text = String::from_utf8(bytes).unwrap();
                    let header = |name: &str| {
                        text.lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(key, _)| key.eq_ignore_ascii_case(name))
                            .map(|(_, value)| value.trim().to_owned())
                    };
                    let request = Request {
                        range: header("range"),
                        if_range: header("if-range"),
                    };
                    let index = {
                        let mut list = recorded.lock().unwrap();
                        let index = list.len();
                        list.push(request.clone());
                        index
                    };
                    let response = handler(index, &request);
                    let mut headers =
                        format!("HTTP/1.1 {} Test\r\nConnection: close\r\n", response.status);
                    if !response
                        .headers
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    {
                        headers.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
                    }
                    for (name, value) in response.headers {
                        headers.push_str(&format!("{name}: {value}\r\n"));
                    }
                    headers.push_str("\r\n");
                    stream.write_all(headers.as_bytes()).await.unwrap();
                    stream.write_all(&response.body).await.unwrap();
                    stream.shutdown().await.unwrap();
                });
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn manifest(path: &Path, server: &Server, revision: &str, bytes: &[u8]) -> PathBuf {
    let manifest = ModelManifest {
        schema_version: 1,
        model_id: "download-fixture".into(),
        revision: revision.into(),
        license: "MIT".into(),
        source_url: "https://example.com/test-fixture".into(),
        files: vec![ModelFile {
            path: "weights/model.bin".into(),
            url: server.url.clone(),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        }],
    };
    let file = path.join(format!("manifest-{revision}.json"));
    fs::write(&file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    file
}

fn data() -> Vec<u8> {
    (0..131072).map(|n| (n % 251) as u8).collect()
}

fn offset(request: &Request) -> usize {
    request
        .range
        .as_deref()
        .unwrap()
        .strip_prefix("bytes=")
        .unwrap()
        .strip_suffix('-')
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn resumes_interrupted_body_with_range_and_if_range() {
    let bytes = data();
    let served = bytes.clone();
    let server = Server::start(move |index, request| {
        if index == 0 {
            Reply::truncated(&served, 0, 32768)
        } else {
            Reply::remaining(&served, offset(request))
        }
    })
    .await;
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().join("data")).unwrap();
    let source = manifest(temporary.path(), &server, "v1", &bytes);
    let installed = manager.setup(source.to_str().unwrap()).await.unwrap();
    assert_eq!(
        fs::read(installed.path.join("weights/model.bin")).unwrap(),
        bytes
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].range.as_deref(), Some("bytes=32768-"));
    assert_eq!(requests[1].if_range.as_deref(), Some("\"version-one\""));
    assert_eq!(manager.status().unwrap().unwrap().revision, "v1");
}

#[tokio::test]
async fn resumes_a_partial_preserved_after_retry_exhaustion() {
    let bytes = data();
    let served = bytes.clone();
    let server = Server::start(move |index, request| {
        let start = request.range.as_ref().map(|_| offset(request)).unwrap_or(0);
        if index < 4 {
            Reply::truncated(&served, start, 1024)
        } else {
            Reply::remaining(&served, start)
        }
    })
    .await;
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().join("data")).unwrap();
    let source = manifest(temporary.path(), &server, "v1", &bytes);
    let error = manager.setup(source.to_str().unwrap()).await.unwrap_err();
    assert!(format!("{error:#}").contains("resume"));
    assert!(manager.status().unwrap().is_none());
    let installed = manager.setup(source.to_str().unwrap()).await.unwrap();
    assert_eq!(
        fs::read(installed.path.join("weights/model.bin")).unwrap(),
        bytes
    );
    assert_eq!(
        server.requests.lock().unwrap()[4].range.as_deref(),
        Some("bytes=4096-")
    );
}

#[tokio::test]
async fn replaces_partial_when_server_ignores_range() {
    let bytes = data();
    let served = bytes.clone();
    let server = Server::start(move |index, _| {
        if index == 0 {
            Reply::truncated(&served, 0, 4096)
        } else {
            Reply::full(&served)
        }
    })
    .await;
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().join("data")).unwrap();
    let source = manifest(temporary.path(), &server, "v1", &bytes);
    let installed = manager.setup(source.to_str().unwrap()).await.unwrap();
    assert_eq!(
        fs::read(installed.path.join("weights/model.bin")).unwrap(),
        bytes
    );
    assert_eq!(
        server.requests.lock().unwrap()[1].range.as_deref(),
        Some("bytes=4096-")
    );
}

#[tokio::test]
async fn restarts_after_consistent_416_without_accepting_error_body() {
    let bytes = data();
    let served = bytes.clone();
    let server = Server::start(move |index, _| match index {
        0 => Reply::truncated(&served, 0, 4096),
        1 => Reply {
            status: 416,
            headers: vec![("Content-Range", format!("bytes */{}", served.len()))],
            body: b"range unavailable".to_vec(),
        },
        _ => Reply::full(&served),
    })
    .await;
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().join("data")).unwrap();
    let source = manifest(temporary.path(), &server, "v1", &bytes);
    let installed = manager.setup(source.to_str().unwrap()).await.unwrap();
    assert_eq!(
        fs::read(installed.path.join("weights/model.bin")).unwrap(),
        bytes
    );
    assert!(server.requests.lock().unwrap()[2].range.is_none());
}

#[tokio::test]
async fn rejects_wrong_content_range() {
    let bytes = data();
    let served = bytes.clone();
    let server = Server::start(move |index, _| {
        if index == 0 {
            Reply::truncated(&served, 0, 4096)
        } else {
            Reply::remaining(&served, 4095)
        }
    })
    .await;
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().join("data")).unwrap();
    let source = manifest(temporary.path(), &server, "v1", &bytes);
    let error = manager.setup(source.to_str().unwrap()).await.unwrap_err();
    assert!(format!("{error:#}").contains("Content-Range"));
    assert!(manager.status().unwrap().is_none());
}

#[tokio::test]
async fn failed_update_preserves_previous_verified_installation() {
    let bytes = data();
    let served = bytes.clone();
    let server = Server::start(move |_, _| Reply::full(&served)).await;
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().join("data")).unwrap();
    let initial = manifest(temporary.path(), &server, "v1", &bytes);
    let installed = manager.setup(initial.to_str().unwrap()).await.unwrap();
    let replacement = manifest(temporary.path(), &server, "v2", &vec![7; bytes.len()]);
    let error = manager
        .update(Some(replacement.to_str().unwrap()))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("SHA-256 mismatch"));
    let current = manager.status().unwrap().unwrap();
    assert_eq!(current.path, installed.path);
    assert_eq!(current.revision, "v1");
    assert_eq!(
        fs::read(current.path.join("weights/model.bin")).unwrap(),
        bytes
    );
}

#[tokio::test]
async fn setup_is_idempotent_and_repairs_corrupt_installed_files() {
    let bytes = data();
    let served = bytes.clone();
    let server = Server::start(move |_, _| Reply::full(&served)).await;
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().join("data")).unwrap();
    let source = manifest(temporary.path(), &server, "v1", &bytes);
    let first = manager.setup(source.to_str().unwrap()).await.unwrap();
    let second = manager.setup(source.to_str().unwrap()).await.unwrap();
    assert_eq!(first.path, second.path);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    fs::write(first.path.join("weights/model.bin"), b"corrupted").unwrap();
    let repaired = manager.update(None).await.unwrap();
    assert_ne!(repaired.path, first.path);
    assert_eq!(
        fs::read(repaired.path.join("weights/model.bin")).unwrap(),
        bytes
    );
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn validates_paths_and_requires_declared_integrity_before_network_io() {
    let server = Server::start(|_, _| Reply::full(b"model")).await;
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().join("data")).unwrap();
    let source = manifest(temporary.path(), &server, "v1", b"model");
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&source).unwrap()).unwrap();
    for path in [
        "../outside.bin",
        "/outside.bin",
        "a/../../outside.bin",
        "a\\outside.bin",
        "C:outside.bin",
        "con",
        "foo/./bar",
    ] {
        let mut invalid = original.clone();
        invalid["files"][0]["path"] = path.into();
        fs::write(&source, serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert!(
            manager.setup(source.to_str().unwrap()).await.is_err(),
            "path {path} accepted"
        );
    }
    let mut invalid = original;
    invalid["files"][0]["sha256"] = "missing-checksum".into();
    fs::write(&source, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(manager.setup(source.to_str().unwrap()).await.is_err());
    assert!(server.requests.lock().unwrap().is_empty());
    assert!(!temporary.path().join("outside.bin").exists());
}

#[tokio::test]
async fn uninstall_removes_only_managed_models_and_is_idempotent() {
    let server = Server::start(|_, _| Reply::full(b"model")).await;
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("data");
    let manager = ModelManager::new(root.clone()).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(root.join("config.toml"), "retained = true").unwrap();
    let source = manifest(temporary.path(), &server, "v1", b"model");
    manager.setup(source.to_str().unwrap()).await.unwrap();
    manager.uninstall().unwrap();
    manager.uninstall().unwrap();
    assert!(manager.status().unwrap().is_none());
    assert_eq!(
        fs::read_to_string(root.join("config.toml")).unwrap(),
        "retained = true"
    );
    assert!(!root.join("models").exists());
}

#[test]
fn refuses_to_remove_unmanaged_model_directory() {
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().to_owned()).unwrap();
    fs::create_dir(temporary.path().join("models")).unwrap();
    let unrelated = temporary.path().join("models/user-owned.bin");
    fs::write(&unrelated, b"preserve").unwrap();
    assert!(manager.uninstall().is_err());
    assert_eq!(fs::read(unrelated).unwrap(), b"preserve");
}

#[test]
fn status_does_not_create_a_data_directory_or_lock() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("uncreated/data");
    let manager = ModelManager::new(root.clone()).unwrap();
    assert!(manager.status().unwrap().is_none());
    assert!(!root.exists());
    assert!(!temporary.path().join("uncreated").exists());
}

#[tokio::test]
async fn storage_lock_rejects_competing_setup_and_uninstall() {
    let temporary = tempfile::tempdir().unwrap();
    let manager = ModelManager::new(temporary.path().to_owned()).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(temporary.path().join(".dessa-models.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    assert!(
        format!(
            "{:#}",
            manager
                .setup("not-read-while-locked.json")
                .await
                .unwrap_err()
        )
        .contains("busy")
    );
    assert!(format!("{:#}", manager.uninstall().unwrap_err()).contains("busy"));
}

#[cfg(unix)]
#[test]
fn refuses_a_symlink_model_root_without_touching_target() {
    let temporary = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("preserve"), b"safe").unwrap();
    let manager = ModelManager::new(temporary.path().to_owned()).unwrap();
    std::os::unix::fs::symlink(outside.path(), temporary.path().join("models")).unwrap();
    assert!(manager.uninstall().is_err());
    assert_eq!(fs::read(outside.path().join("preserve")).unwrap(), b"safe");
}

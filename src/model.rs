//! Transactional model storage and resumable, integrity-checked artifact downloads.
//!
//! A manifest describes files, not executable installation hooks. Downloading it
//! never starts a process or claims that the files form a usable inference engine.

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode, Url, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const OFFICIAL_MODEL_URL: &str = "https://block.xyz/dessa";
pub const OFFICIAL_MODEL_UNAVAILABLE: &str = "An official Dessa model download, model license, and inference contract have not been verified. See https://block.xyz/dessa. Supply --manifest with a trusted model manifest when you have access; downloading files alone does not enable inference.";
const MARKER: &str = "dessa model storage v1\n";
const MANIFEST_LIMIT: usize = 1024 * 1024;
const ATTEMPTS: usize = 4;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelManifest {
    pub schema_version: u32,
    pub model_id: String,
    pub revision: String,
    pub license: String,
    pub source_url: String,
    pub files: Vec<ModelFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelFile {
    pub path: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledModel {
    pub model_id: String,
    pub revision: String,
    pub path: PathBuf,
    pub manifest_source: String,
    pub license: String,
    pub source_url: String,
    pub installed_at_unix: u64,
    pub manifest_sha256: String,
    pub installation_id: String,
}

#[derive(Clone)]
pub struct ModelManager {
    root: PathBuf,
    client: Client,
}

#[derive(Default, Serialize, Deserialize)]
struct PartialState {
    validator: Option<String>,
}

enum Attempt {
    Received,
    Retry(String, Duration),
}

impl ModelManager {
    /// `root` is the application's data directory. Only its `models` child is
    /// managed or removed; unrelated files in `root` are preserved.
    pub fn new(root: PathBuf) -> Result<Self> {
        let root = resolve_data_root(&root)?;
        let client = Client::builder()
            .user_agent(concat!("dessa/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.error("too many redirects")
                } else if allowed_url(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("redirect must use HTTPS or loopback HTTP without credentials")
                }
            }))
            .build()?;
        Ok(Self { root, client })
    }

    pub async fn setup(&self, manifest_source: &str) -> Result<InstalledModel> {
        ensure!(!manifest_source.is_empty(), OFFICIAL_MODEL_UNAVAILABLE);
        let _lock = self.lock()?;
        self.setup_locked(manifest_source).await
    }

    /// Re-read the original source when a replacement manifest is not supplied.
    pub async fn update(&self, manifest_source: Option<&str>) -> Result<InstalledModel> {
        let _lock = self.lock()?;
        let source = match manifest_source {
            Some(source) => source.to_owned(),
            None => {
                self.status()?
                    .context("no model installed; use `dessa setup --manifest <path-or-url>`")?
                    .manifest_source
            }
        };
        self.setup_locked(&source).await
    }

    /// Read the last atomically activated installation. This is installation
    /// metadata, not an inference-readiness claim or a full on-disk hash audit.
    pub fn status(&self) -> Result<Option<InstalledModel>> {
        let models = self.root.join("models");
        if !exists_no_symlink(&models)? {
            return Ok(None);
        }
        self.check_model_root()?;
        let current = models.join("current.json");
        if !exists_no_symlink(&current)? {
            return Ok(None);
        }
        let data = read_bounded(&current, MANIFEST_LIMIT)?;
        let installed: InstalledModel =
            serde_json::from_slice(&data).context("read installed model receipt")?;
        self.check_receipt(&installed)?;
        Ok(Some(installed))
    }

    /// Remove installed models and incomplete downloads, preserving the CLI,
    /// configuration, and every other child of the application's data directory.
    pub fn uninstall(&self) -> Result<()> {
        let _lock = self.lock()?;
        let models = self.root.join("models");
        if !exists_no_symlink(&models)? {
            return Ok(());
        }
        self.check_model_root()?;
        fs::remove_dir_all(models).context("remove managed model storage")
    }

    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.root).context("create application data directory")?;
        ensure_real_dir(&self.root)?;
        let path = self.root.join(".dessa-models.lock");
        exists_no_symlink(&path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        fs2::FileExt::try_lock_exclusive(&file)
            .context("model storage is busy; another setup, update, or uninstall is running")?;
        Ok(file)
    }

    fn check_model_root(&self) -> Result<()> {
        let models = self.root.join("models");
        ensure_real_dir(&models)?;
        let marker = models.join(".dessa-managed-v1");
        ensure!(
            exists_no_symlink(&marker)?,
            "refusing unmanaged models directory"
        );
        ensure!(
            read_bounded(&marker, 128)? == MARKER.as_bytes(),
            "invalid model storage marker"
        );
        Ok(())
    }

    fn prepare_model_root(&self) -> Result<()> {
        let models = self.root.join("models");
        if !exists_no_symlink(&models)? {
            fs::create_dir(&models)?;
        }
        ensure_real_dir(&models)?;
        let marker = models.join(".dessa-managed-v1");
        if !exists_no_symlink(&marker)? {
            ensure!(
                fs::read_dir(&models)?.next().is_none(),
                "refusing to adopt a nonempty unmanaged models directory"
            );
            atomic_write(&marker, MARKER.as_bytes())?;
        }
        self.check_model_root()?;
        ensure_subdirs(&models, Path::new("downloads"))?;
        ensure_subdirs(&models, Path::new("installed"))?;
        Ok(())
    }

    fn check_receipt(&self, model: &InstalledModel) -> Result<()> {
        validate_hash(&model.manifest_sha256)?;
        ensure!(
            model
                .installation_id
                .starts_with(&format!("{}-", model.manifest_sha256))
                && model
                    .installation_id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b'-')
                && model.installation_id.len() <= 160,
            "invalid installation identifier"
        );
        let install = self
            .root
            .join("models/installed")
            .join(&model.installation_id);
        let expected = install.join("payload");
        ensure!(
            model.path == expected,
            "installed model path escapes managed storage"
        );
        ensure_real_dir(&self.root.join("models/installed"))?;
        ensure_real_dir(&install)?;
        ensure_real_dir(&expected)?;
        Ok(())
    }

    async fn setup_locked(&self, source: &str) -> Result<InstalledModel> {
        ensure!(!source.is_empty(), OFFICIAL_MODEL_UNAVAILABLE);
        let (manifest, source) = self.load_manifest(source).await?;
        validate_manifest(&manifest)?;
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        let key = digest_hex(&manifest_bytes);
        self.prepare_model_root()?;
        if let Some(current) = self.status()?
            && current.manifest_sha256 == key
            && verify_files(&current.path, &manifest.files).await?
        {
            // Preserve the latest explicitly supplied source for future updates.
            let mut current = current;
            current.manifest_source = source;
            atomic_write(
                &self.root.join("models/current.json"),
                &serde_json::to_vec_pretty(&current)?,
            )?;
            return Ok(current);
        }

        let models = self.root.join("models");
        let staging = models.join("downloads").join(&key);
        ensure_subdirs(&models, Path::new("downloads").join(&key).as_path())?;
        let payload = staging.join("payload");
        ensure_subdirs(&staging, Path::new("payload"))?;
        ensure_subdirs(&staging, Path::new("partial"))?;
        for (index, file) in manifest.files.iter().enumerate() {
            let relative = Path::new(&file.path);
            if let Some(parent) = relative.parent() {
                ensure_subdirs(&payload, parent)?;
            }
            let destination = payload.join(relative);
            let partial = staging.join("partial").join(format!("{index}.part"));
            let state = staging.join("partial").join(format!("{index}.json"));
            self.download_file(file, &destination, &partial, &state)
                .await
                .with_context(|| format!("download model artifact {}", file.path))?;
        }
        atomic_write(&staging.join("manifest.json"), &manifest_bytes)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let installation_id = format!(
            "{key}-{}-{}-{}",
            now.as_nanos(),
            std::process::id(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        let install = models.join("installed").join(&installation_id);
        let installed = InstalledModel {
            model_id: manifest.model_id,
            revision: manifest.revision,
            path: install.join("payload"),
            manifest_source: source,
            license: manifest.license,
            source_url: manifest.source_url,
            installed_at_unix: now.as_secs(),
            manifest_sha256: key,
            installation_id,
        };
        atomic_write(
            &staging.join("receipt.json"),
            &serde_json::to_vec_pretty(&installed)?,
        )?;
        fs::rename(&staging, &install).context("activate verified model directory")?;
        atomic_write(
            &models.join("current.json"),
            &serde_json::to_vec_pretty(&installed)?,
        )?;
        Ok(installed)
    }

    async fn load_manifest(&self, source: &str) -> Result<(ModelManifest, String)> {
        let (bytes, canonical_source) = if source.contains("://") {
            let url = parse_url(source)?;
            let response = self
                .client
                .get(url.clone())
                .header(header::ACCEPT_ENCODING, "identity")
                .send()
                .await
                .map_err(|e| e.without_url())
                .context("fetch model manifest")?;
            ensure!(
                response.status().is_success(),
                "manifest server returned HTTP {}",
                response.status()
            );
            if let Some(length) = response.content_length() {
                ensure!(
                    length <= MANIFEST_LIMIT as u64,
                    "model manifest exceeds 1 MiB"
                );
            }
            let mut stream = response.bytes_stream();
            let mut bytes = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| e.without_url())?;
                ensure!(
                    chunk.len() <= MANIFEST_LIMIT - bytes.len(),
                    "model manifest exceeds 1 MiB"
                );
                bytes.extend_from_slice(&chunk);
            }
            (bytes, url.to_string())
        } else {
            let path = fs::canonicalize(source).context("open model manifest")?;
            (
                read_bounded(&path, MANIFEST_LIMIT)?,
                path.to_string_lossy().into_owned(),
            )
        };
        Ok((
            serde_json::from_slice(&bytes).context("parse model manifest JSON")?,
            canonical_source,
        ))
    }

    async fn download_file(
        &self,
        artifact: &ModelFile,
        destination: &Path,
        partial: &Path,
        state: &Path,
    ) -> Result<()> {
        tracing::info!(artifact = %artifact.path, total = artifact.size, "Preparing model artifact");
        if exists_no_symlink(destination)? {
            if verify_file(destination, artifact).await? {
                artifact_verified(artifact);
                return Ok(());
            }
            fs::remove_file(destination)?;
        }
        exists_no_symlink(partial)?;
        exists_no_symlink(state)?;
        let mut last_error = String::new();
        for attempt in 0..ATTEMPTS {
            let size = file_len(partial)?.unwrap_or(0);
            if size > artifact.size {
                remove_if_present(partial)?;
                remove_if_present(state)?;
            } else if size == artifact.size && (size > 0 || partial.exists()) {
                if !verify_file(partial, artifact).await? {
                    remove_if_present(partial)?;
                    remove_if_present(state)?;
                    bail!("SHA-256 mismatch; corrupt partial download removed");
                }
                fs::rename(partial, destination)?;
                remove_if_present(state)?;
                artifact_verified(artifact);
                return Ok(());
            }
            match self.download_attempt(artifact, partial, state).await? {
                Attempt::Received => {
                    if file_len(partial)? == Some(artifact.size) {
                        ensure!(
                            verify_file(partial, artifact).await? || {
                                remove_if_present(partial)?;
                                remove_if_present(state)?;
                                false
                            },
                            "SHA-256 mismatch; corrupt partial download removed"
                        );
                        fs::rename(partial, destination)?;
                        remove_if_present(state)?;
                        artifact_verified(artifact);
                        return Ok(());
                    }
                    last_error = "server returned only part of the requested range".into();
                }
                Attempt::Retry(reason, delay) => {
                    last_error = reason;
                    if attempt + 1 < ATTEMPTS {
                        tokio::time::sleep(delay.max(Duration::from_millis(100 << attempt))).await;
                    }
                }
            }
        }
        bail!(
            "download interrupted after {ATTEMPTS} attempts ({last_error}); rerun setup to resume the preserved partial file"
        )
    }

    async fn download_attempt(
        &self,
        artifact: &ModelFile,
        partial: &Path,
        state_path: &Path,
    ) -> Result<Attempt> {
        let offset = file_len(partial)?.unwrap_or(0);
        let state: PartialState = if state_path.exists() {
            serde_json::from_slice(&read_bounded(state_path, 8192)?)
                .context("read download resume metadata")?
        } else {
            PartialState::default()
        };
        let mut request = self
            .client
            .get(parse_url(&artifact.url)?)
            .header(header::ACCEPT_ENCODING, "identity");
        if offset > 0 {
            tracing::info!(artifact = %artifact.path, bytes = offset, total = artifact.size, "Resuming model artifact");
            request = request.header(header::RANGE, format!("bytes={offset}-"));
            if let Some(validator) = &state.validator {
                request = request.header(header::IF_RANGE, validator);
            }
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                return Ok(Attempt::Retry(
                    error.without_url().to_string(),
                    Duration::ZERO,
                ));
            }
        };
        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            let total = response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes */"))
                .and_then(|v| v.parse::<u64>().ok());
            ensure!(
                offset > 0 && total == Some(artifact.size),
                "server rejected byte range with an inconsistent or missing total length"
            );
            // The server cannot honor this saved range. Restart safely; never
            // append its error body or infer completeness from status 416 alone.
            remove_if_present(partial)?;
            remove_if_present(state_path)?;
            return Ok(Attempt::Retry(
                "server rejected the saved range; restarting".into(),
                Duration::ZERO,
            ));
        }
        if status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::REQUEST_TIMEOUT
            || status.is_server_error()
        {
            let delay = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            ensure!(
                delay <= 30,
                "server requested a retry after {delay} seconds; rerun setup later to resume"
            );
            return Ok(Attempt::Retry(
                format!("HTTP {status}"),
                Duration::from_secs(delay),
            ));
        }
        ensure!(
            status == StatusCode::OK || status == StatusCode::PARTIAL_CONTENT,
            "artifact server returned HTTP {status}"
        );
        if let Some(encoding) = response.headers().get(header::CONTENT_ENCODING) {
            ensure!(
                encoding == "identity",
                "encoded downloads cannot be resumed safely"
            );
        }
        let (write_offset, expected_bytes) = if status == StatusCode::PARTIAL_CONTENT {
            let value = response
                .headers()
                .get(header::CONTENT_RANGE)
                .context("206 response is missing Content-Range")?
                .to_str()?;
            let (start, end, total) = parse_content_range(value)?;
            ensure!(
                start == offset && total == artifact.size,
                "Content-Range does not match the requested offset and manifest size"
            );
            (offset, end - start + 1)
        } else {
            ensure!(
                !response.headers().contains_key(header::CONTENT_RANGE),
                "200 response unexpectedly includes Content-Range"
            );
            if offset > 0 {
                tracing::info!(artifact = %artifact.path, total = artifact.size, "Server returned the full artifact; restarting download");
            }
            (0, artifact.size)
        };
        if let Some(length) = response.headers().get(header::CONTENT_LENGTH) {
            ensure!(
                length.to_str()?.parse::<u64>()? == expected_bytes,
                "Content-Length does not match the manifest or requested range"
            );
        }
        let validator = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.starts_with("W/"))
            .or_else(|| {
                response
                    .headers()
                    .get(header::LAST_MODIFIED)
                    .and_then(|v| v.to_str().ok())
            })
            .map(str::to_owned);
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(write_offset == 0)
            .append(write_offset > 0)
            .open(partial)
            .await?;
        atomic_write(
            state_path,
            &serde_json::to_vec(&PartialState { validator })?,
        )?;
        let mut stream = response.bytes_stream();
        let mut received = 0_u64;
        let mut last_progress = tokio::time::Instant::now();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    file.flush().await?;
                    return Ok(Attempt::Retry(
                        error.without_url().to_string(),
                        Duration::ZERO,
                    ));
                }
            };
            ensure!(
                chunk.len() as u64 <= expected_bytes - received,
                "download body exceeds declared file or range length"
            );
            file.write_all(&chunk).await?;
            received += chunk.len() as u64;
            if last_progress.elapsed() >= Duration::from_secs(2) {
                tracing::info!(artifact = %artifact.path, bytes = write_offset + received, total = artifact.size, "Downloading model artifact");
                last_progress = tokio::time::Instant::now();
            }
        }
        file.flush().await?;
        file.sync_all().await?;
        if received != expected_bytes {
            return Ok(Attempt::Retry(
                "download body ended before its declared length".into(),
                Duration::ZERO,
            ));
        }
        Ok(Attempt::Received)
    }
}

fn artifact_verified(artifact: &ModelFile) {
    tracing::info!(artifact = %artifact.path, bytes = artifact.size, total = artifact.size, "Model artifact SHA-256 verified");
}

fn allowed_url(url: &Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return false;
    }
    if url.scheme() == "https" {
        return true;
    }
    url.scheme() == "http"
        && url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
}

fn resolve_data_root(path: &Path) -> Result<PathBuf> {
    let mut ancestor = std::path::absolute(path).context("resolve application data directory")?;
    let mut missing = Vec::new();
    while !ancestor.try_exists()? {
        missing.push(
            ancestor
                .file_name()
                .context("invalid application data directory")?
                .to_owned(),
        );
        ensure!(
            ancestor.pop(),
            "application data directory has no existing ancestor"
        );
    }
    let mut resolved = fs::canonicalize(ancestor).context("resolve application data directory")?;
    ensure_real_dir(&resolved)?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn parse_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).context("invalid artifact or manifest URL")?;
    ensure!(
        allowed_url(&url),
        "URLs must use HTTPS or loopback HTTP and contain no credentials or fragment"
    );
    Ok(url)
}

fn validate_manifest(manifest: &ModelManifest) -> Result<()> {
    ensure!(
        manifest.schema_version == 1,
        "unsupported model manifest schema_version"
    );
    for (name, value) in [
        ("model_id", &manifest.model_id),
        ("revision", &manifest.revision),
        ("license", &manifest.license),
    ] {
        ensure!(
            !value.trim().is_empty() && value.len() <= 256,
            "manifest {name} must contain 1 to 256 bytes"
        );
    }
    parse_url(&manifest.source_url)?;
    ensure!(
        !manifest.files.is_empty() && manifest.files.len() <= 4096,
        "manifest must list 1 to 4096 files"
    );
    let mut paths = HashSet::new();
    for file in &manifest.files {
        validate_relative_path(&file.path)?;
        ensure!(
            paths.insert(file.path.to_lowercase()),
            "duplicate or case-conflicting artifact path"
        );
        parse_url(&file.url)?;
        validate_hash(&file.sha256)?;
    }
    for path in &paths {
        for (position, _) in path.match_indices('/') {
            ensure!(
                !paths.contains(&path[..position]),
                "artifact paths conflict as a file and directory"
            );
        }
    }
    Ok(())
}

fn validate_relative_path(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 1024 && !value.contains(['\\', ':']),
        "invalid artifact path"
    );
    for component in value.split('/') {
        ensure!(
            !component.is_empty()
                && component != "."
                && component != ".."
                && !component.ends_with(['.', ' '])
                && !component
                    .chars()
                    .any(|c| c.is_control() || "<>\"|?*".contains(c)),
            "artifact path must be a portable relative file path"
        );
        let stem = component
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let numbered_device = stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9');
        ensure!(
            !matches!(stem.as_str(), "con" | "prn" | "aux" | "nul") && !numbered_device,
            "reserved device name in artifact path"
        );
    }
    Ok(())
}

fn validate_hash(value: &str) -> Result<()> {
    ensure!(
        value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()),
        "sha256 must contain exactly 64 hexadecimal characters"
    );
    Ok(())
}

fn parse_content_range(value: &str) -> Result<(u64, u64, u64)> {
    let (range, total) = value
        .strip_prefix("bytes ")
        .context("invalid Content-Range unit")?
        .split_once('/')
        .context("invalid Content-Range")?;
    let (start, end) = range
        .split_once('-')
        .context("invalid Content-Range bounds")?;
    let (start, end, total) = (
        start.parse::<u64>()?,
        end.parse::<u64>()?,
        total.parse::<u64>()?,
    );
    ensure!(start <= end && end < total, "invalid Content-Range bounds");
    Ok((start, end, total))
}

fn exists_no_symlink(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                !metadata.file_type().is_symlink(),
                "refusing symbolic link in model storage: {}",
                path.display()
            );
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn ensure_real_dir(path: &Path) -> Result<()> {
    ensure!(
        exists_no_symlink(path)? && fs::metadata(path)?.is_dir(),
        "expected model storage directory: {}",
        path.display()
    );
    Ok(())
}

fn ensure_subdirs(root: &Path, relative: &Path) -> Result<()> {
    ensure_real_dir(root)?;
    let mut directory = root.to_owned();
    for component in relative.components() {
        ensure!(
            matches!(component, std::path::Component::Normal(_)),
            "invalid model storage directory"
        );
        directory.push(component);
        if !exists_no_symlink(&directory)? {
            fs::create_dir(&directory)?;
        }
        ensure_real_dir(&directory)?;
    }
    Ok(())
}

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= limit, "model metadata exceeds size limit");
    Ok(data)
}

fn file_len(path: &Path) -> Result<Option<u64>> {
    if !exists_no_symlink(path)? {
        return Ok(None);
    }
    let metadata = fs::metadata(path)?;
    ensure!(
        metadata.is_file(),
        "expected regular model file: {}",
        path.display()
    );
    Ok(Some(metadata.len()))
}

fn remove_if_present(path: &Path) -> Result<()> {
    if exists_no_symlink(path)? {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    exists_no_symlink(path)?;
    let temporary = path.with_file_name(format!(
        ".dessa-write-{}-{}",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn digest_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

async fn verify_files(root: &Path, files: &[ModelFile]) -> Result<bool> {
    for file in files {
        tracing::info!(artifact = %file.path, total = file.size, "Checking installed model artifact");
        let relative = Path::new(&file.path);
        let mut parent = root.to_owned();
        if let Some(components) = relative.parent() {
            for component in components.components() {
                parent.push(component);
                if !exists_no_symlink(&parent)? {
                    return Ok(false);
                }
                ensure_real_dir(&parent)?;
            }
        }
        if !verify_file(&root.join(relative), file).await? {
            return Ok(false);
        }
        artifact_verified(file);
    }
    Ok(true)
}

async fn verify_file(path: &Path, artifact: &ModelFile) -> Result<bool> {
    if file_len(path)? != Some(artifact.size) {
        return Ok(false);
    }
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let length = file.read(&mut buffer).await?;
        if length == 0 {
            break;
        }
        hasher.update(&buffer[..length]);
    }
    Ok(format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(&artifact.sha256))
}

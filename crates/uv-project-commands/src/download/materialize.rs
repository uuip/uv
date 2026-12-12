use std::io;
use std::path::{Path, absolute};
use std::sync::Arc;

use anyhow::{Result, bail};
use futures::StreamExt;
use tempfile::TempPath;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;
use uuid::Uuid;

use uv_client::{RegistryClient, RetryState};
use uv_command_support::Printer;
use uv_distribution_types::{CanonicalFileLocation, IndexUrl};
use uv_extract::hash::{HashReader, Hasher};
use uv_fs::verbatim_path;
use uv_pypi_types::HashDigest;
use uv_redacted::SafeUrl;

use super::artifact::{
    ArtifactSource, DownloadArtifact, artifact_destination_error, artifact_exists,
};
use super::reporter::DownloadProjectReporter;

/// Outcome of materializing a single artifact.
#[derive(Clone, Copy)]
enum MaterializeOutcome {
    Written,
    /// A regular file already occupied the destination.
    AlreadyExisted,
}

/// Summary of a download run.
#[derive(Default)]
pub(super) struct DownloadReport {
    pub(super) written: usize,
    pub(super) already_existed: usize,
}

impl DownloadReport {
    fn record(&mut self, outcome: MaterializeOutcome) {
        match outcome {
            MaterializeOutcome::Written => self.written += 1,
            MaterializeOutcome::AlreadyExisted => self.already_existed += 1,
        }
    }
}

pub(super) async fn materialize_artifacts(
    artifacts: Vec<DownloadArtifact>,
    client: RegistryClient,
    semaphore: Arc<Semaphore>,
    printer: Printer,
) -> Result<DownloadReport> {
    let client = Arc::new(client);
    let reporter = Arc::new(DownloadProjectReporter::new(printer));
    let mut report = DownloadReport::default();
    let mut tasks = JoinSet::new();

    for artifact in artifacts {
        match &artifact.source {
            ArtifactSource::Path { .. } => {
                report.record(artifact.materialize(&client, &reporter).await?);
            }
            ArtifactSource::Registry { .. } | ArtifactSource::Url(_) => {
                let client = Arc::clone(&client);
                let semaphore = Arc::clone(&semaphore);
                let reporter = Arc::clone(&reporter);
                tasks.spawn(async move {
                    let _permit = semaphore.acquire_owned().await.map_err(|_| {
                        anyhow::anyhow!("downloads semaphore was unexpectedly closed")
                    })?;
                    artifact.materialize(&client, &reporter).await
                });
            }
        }
    }

    // Drain spawned downloads. Abort remaining tasks on the first failure so we don't
    // leak half-written partials from unrelated downloads.
    while let Some(join_res) = tasks.join_next().await {
        match join_res {
            Ok(Ok(outcome)) => report.record(outcome),
            Ok(Err(err)) => {
                tasks.abort_all();
                return Err(err);
            }
            Err(join_err) => {
                tasks.abort_all();
                bail!("download task panicked: {join_err}");
            }
        }
    }

    reporter.on_complete();
    Ok(report)
}

impl DownloadArtifact {
    async fn materialize(
        self,
        client: &RegistryClient,
        reporter: &DownloadProjectReporter,
    ) -> Result<MaterializeOutcome> {
        // A reusable destination needs neither a proxy mapping nor a usable source path.
        if artifact_exists(&self.destination)? {
            return Ok(MaterializeOutcome::AlreadyExisted);
        }
        let url = match self.source {
            ArtifactSource::Registry { index, location } => {
                registry_artifact_url(client, &index, &location)?
            }
            ArtifactSource::Url(url) => url,
            ArtifactSource::Path { path, url } => {
                return materialize_local_artifact(&path, &url, &self.destination, &self.hashes)
                    .await;
            }
        };
        if url.scheme() == "file" {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("invalid file path in artifact URL: {url}"))?;
            return materialize_local_artifact(&path, &url, &self.destination, &self.hashes).await;
        }
        download_to(
            client,
            reporter,
            self.filename,
            url,
            &self.destination,
            &self.hashes,
        )
        .await
    }
}

fn registry_artifact_url(
    client: &RegistryClient,
    index: &IndexUrl,
    location: &CanonicalFileLocation,
) -> Result<SafeUrl> {
    if let Some(route) = client.index_locations().proxy_route_for(index) {
        Ok(route.artifact_url_for_request(location)?)
    } else {
        Ok(location.to_url()?)
    }
}

/// Copy and verify locked local archives before publishing independent output files.
async fn materialize_local_artifact(
    path: &Path,
    url: &SafeUrl,
    dst: &Path,
    expected: &[HashDigest],
) -> Result<MaterializeOutcome> {
    if expected.is_empty() {
        return copy_or_link(path, url, dst);
    }

    let mut hashers: Vec<Hasher> = expected
        .iter()
        .map(|hash| Hasher::from(hash.algorithm()))
        .collect();
    let source = fs_err::tokio::File::open(path).await?;
    let mut reader = HashReader::new(source, &mut hashers);
    let (partial, file) = PartialFile::create(dst)?;
    let mut file = fs_err::tokio::File::from_std(file);
    let copied = tokio::io::copy(&mut reader, &mut file).await?;
    file.flush().await?;
    drop(file);
    drop(reader);
    verify_download_hashes(url, expected, hashers)?;
    ensure_nonempty_artifact(url, copied)?;
    partial.persist(dst)
}

/// A temporary sibling of the destination, removed on failure or cancellation.
struct PartialFile(TempPath);

impl PartialFile {
    fn create(dst: &Path) -> io::Result<(Self, fs_err::File)> {
        let path = absolute(
            verbatim_path(dst).with_file_name(format!(".partial-{}", Uuid::new_v4().as_simple())),
        )?;
        // Create the file and its cleanup guard without an intervening cancellation point.
        let file = fs_err::File::create_new(&path)?;
        Ok((Self(TempPath::try_from_path(path)?), file))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// Another writer can finish after the initial destination check. Never replace its file.
    fn persist(self, dst: &Path) -> Result<MaterializeOutcome> {
        if let Err(err) = self.0.persist_noclobber(verbatim_path(dst)) {
            if err.error.kind() == io::ErrorKind::AlreadyExists && artifact_exists(dst)? {
                return Ok(MaterializeOutcome::AlreadyExisted);
            }
            return Err(artifact_destination_error("finalize", dst, &err.error));
        }
        Ok(MaterializeOutcome::Written)
    }
}

/// Stream a remote URL directly to `dst`, verifying hashes when present.
///
/// The response body is chunked to disk via `bytes_stream()` so we never hold the
/// full artifact in memory; hashes are updated incrementally as each chunk arrives.
/// Bytes land in a [`PartialFile`] and are published only after verification.
async fn download_to(
    client: &RegistryClient,
    reporter: &DownloadProjectReporter,
    name: String,
    url: SafeUrl,
    dst: &Path,
    expected_hashes: &[HashDigest],
) -> Result<MaterializeOutcome> {
    let mut retry_state = RetryState::start(
        client.cached_client().uncached().retry_policy(),
        url.clone(),
    );
    let mut progress_id = reporter.on_download_start();
    'download: loop {
        let response = retry_state
            .send(
                client
                    .uncached_client(&url)
                    .get(url.clone())
                    .header("accept-encoding", "identity"),
            )
            .await
            .map_err(|err| anyhow::anyhow!("failed to fetch `{url}`: {err}"))?;

        let status = response.status();
        if status.as_u16() != 200 {
            bail!("failed to fetch `{url}`: HTTP {status}");
        }

        // Each attempt starts with an empty file, fresh hashes, and a new progress bar.
        let size = response.content_length();
        reporter.on_download_response(progress_id, name.clone(), size);

        let mut hashers: Vec<Hasher> = expected_hashes
            .iter()
            .map(|hash| Hasher::from(hash.algorithm()))
            .collect();

        let (partial, file) = PartialFile::create(dst)?;
        let mut file = fs_err::tokio::File::from_std(file);

        let mut downloaded = 0;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    if let Some(backoff) = retry_state.should_retry(&err, 0) {
                        drop(stream);
                        drop(file);
                        drop(partial);
                        reporter.on_download_complete(progress_id);
                        progress_id = reporter.on_download_start();
                        retry_state.sleep_backoff(backoff).await;
                        continue 'download;
                    }
                    return Err(anyhow::anyhow!("failed to read body of `{url}`: {err}"));
                }
            };
            for hasher in &mut hashers {
                hasher.update(&chunk);
            }
            file.write_all(&chunk).await.map_err(|err| {
                anyhow::anyhow!("failed to write `{}`: {err}", partial.path().display())
            })?;
            reporter.on_download_progress(progress_id, chunk.len() as u64);
            downloaded += chunk.len() as u64;
        }

        file.flush().await.map_err(|err| {
            anyhow::anyhow!("failed to flush `{}`: {err}", partial.path().display())
        })?;
        drop(file);

        verify_download_hashes(&url, expected_hashes, hashers)?;
        ensure_nonempty_artifact(&url, downloaded)?;
        let outcome = partial.persist(dst)?;

        reporter.on_download_complete(progress_id);

        return Ok(outcome);
    }
}

fn verify_download_hashes(
    url: &SafeUrl,
    expected: &[HashDigest],
    hashers: Vec<Hasher>,
) -> Result<()> {
    for (expected, hasher) in expected.iter().zip(hashers) {
        let actual: HashDigest = hasher.into();
        if actual.digest() != expected.digest() {
            bail!(
                "hash mismatch for `{url}`:\n  expected {}: {}\n  actual   {}: {}",
                expected.algorithm(),
                expected.digest(),
                actual.algorithm(),
                actual.digest(),
            );
        }
    }
    Ok(())
}

fn ensure_nonempty_artifact(url: &SafeUrl, size: u64) -> Result<()> {
    if size == 0 {
        bail!("empty artifact from `{url}`");
    }
    Ok(())
}

/// Hard-link or copy a local path artifact into the output directory.
///
/// If hard-linking fails, copy through a [`PartialFile`] so an interrupted copy
/// never leaves a half-written file at `dst`.
fn copy_or_link(src: &Path, url: &SafeUrl, dst: &Path) -> Result<MaterializeOutcome> {
    let src = fs_err::canonicalize(src)?;
    ensure_nonempty_artifact(url, fs_err::metadata(&src)?.len())?;
    if fs_err::hard_link(&src, dst).is_err() {
        if artifact_exists(dst)? {
            return Ok(MaterializeOutcome::AlreadyExisted);
        }
        warn!(
            "hard_link {} -> {} failed; copying instead",
            src.display(),
            dst.display()
        );
        let (partial, file) = PartialFile::create(dst)?;
        drop(file);
        let copied = fs_err::copy(&src, partial.path()).map_err(|copy_err| {
            anyhow::anyhow!(
                "failed to copy `{}` to `{}`: {copy_err}",
                src.display(),
                partial.path().display(),
            )
        })?;
        ensure_nonempty_artifact(url, copied)?;
        return partial.persist(dst);
    }
    Ok(MaterializeOutcome::Written)
}

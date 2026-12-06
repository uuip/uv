use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use futures::StreamExt;
use owo_colors::OwoColorize;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;
use uuid::Uuid;

use uv_cache::Cache;
use uv_client::{BaseClientBuilder, RegistryClient, RegistryClientBuilder};
use uv_configuration::{
    ActiveEnvironment, Concurrency, DependencyGroups, ExtrasSpecification, InstallOptions,
    PlatformOs, PyImpl, TargetTriple,
};
use uv_distribution_types::{BuiltDist, Dist, RemoteSource, ResolvedDist, SourceDist};
use uv_extract::hash::Hasher;
use uv_lock::Lock;
use uv_normalize::DefaultExtras;
use uv_platform_tags::Arch;
use uv_preview::Preview;
use uv_pypi_types::HashDigest;
use uv_python_discovery::{ConfigDiscovery, ProjectPythonRequest};
use uv_python_types::{PythonDownloads, PythonPreference, PythonRequest};
use uv_redacted::SafeUrl;
use uv_settings::PythonInstallMirrors;
use uv_warnings::warn_user;
use uv_workspace::{DiscoveryOptions, MemberDiscovery, VirtualProject, WorkspaceCache};

use uv_command_support::{ExitStatus, Printer, UvError};
use uv_dispatch::UniversalState;
use uv_environment_operations::install_target::InstallTarget;
use uv_environment_operations::{
    ProjectEnvironmentPolicy, ProjectEnvironmentTarget, ProjectInterpreter, detect_conflicts,
    store_credentials_from_target,
};
use uv_lock_operations::{LockError, LockMode, LockOperation, LockTarget};
use uv_resolve_operations::loggers::DefaultResolveLogger;
use uv_resolve_operations::{resolution_markers, resolution_tags};
use uv_settings::{FrozenSource, LockCheck, ResolverSettings};

use crate::download_platform::PlatformSpec;
use crate::download_reporter::DownloadProjectReporter;

/// Download the project's pinned dependencies as wheel or sdist files into `output_dir`.
///
/// Resolves (or reads) the lockfile for the requested target platform, then directly
/// downloads every artifact to `output_dir` without extracting, building, or re-archiving.
/// The output files are byte-identical to what was published on the index; their SHA-256
/// matches the hashes in `uv.lock`.
///
/// No virtual environment is created or modified.
#[expect(clippy::too_many_arguments)]
pub async fn download(
    project_dir: &Path,
    lock_check: LockCheck,
    frozen: Option<FrozenSource>,
    extras: ExtrasSpecification,
    groups: DependencyGroups,
    output_dir: PathBuf,
    platform: PlatformOs,
    machine: Arch,
    glibc: Option<(u16, u16)>,
    implementation: PyImpl,
    python: Option<String>,
    install_mirrors: PythonInstallMirrors,
    python_preference: PythonPreference,
    python_downloads: PythonDownloads,
    settings: ResolverSettings,
    client_builder: BaseClientBuilder<'_>,
    concurrency: Concurrency,
    config_discovery: ConfigDiscovery,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
    printer: Printer,
    preview: Preview,
) -> Result<ExitStatus> {
    // 1. Build PlatformSpec -> TargetTriple for the requested target platform. Host
    //    defaults for platform/machine are already filled in by `DownloadSettings::resolve`.
    let spec = PlatformSpec::new(platform, machine, glibc, implementation)
        .map_err(|e| anyhow::anyhow!(e))?;
    let target_triple: TargetTriple = spec.to_target_triple().map_err(|e| anyhow::anyhow!(e))?;

    // 2. Discover the project workspace (no venv creation).
    let project = if frozen.is_some() {
        VirtualProject::discover(
            project_dir,
            &DiscoveryOptions {
                members: MemberDiscovery::None,
                ..DiscoveryOptions::default()
            },
            cache,
            workspace_cache,
        )
        .await?
    } else {
        VirtualProject::discover(
            project_dir,
            &DiscoveryOptions::default(),
            cache,
            workspace_cache,
        )
        .await?
    };

    // Compute the default dependency groups and extras for the workspace.
    let default_groups = project.default_groups()?;
    let groups = groups.with_defaults(default_groups);
    let extras = extras.with_defaults(DefaultExtras::default());

    // Initialize shared state for locking.
    let state = UniversalState::default();

    // 3. Resolve the interpreter using the selected groups' Python requirements.
    //    Frozen downloads use the requirements recorded in the lockfile.
    let lock_target = LockTarget::from(project.workspace());
    let python_request = python.as_deref().map(PythonRequest::parse);
    let project_python = if let Some(frozen_source) = frozen {
        let lock = lock_target
            .read_frozen(frozen_source.into())
            .await
            .map_err(UvError::from)?;
        ProjectPythonRequest::from_requirements(
            python_request,
            Some(project.workspace().install_path().as_path()),
            Some(make_install_target(&project, &lock).python_requirement(&groups)?),
            project_dir,
            config_discovery,
        )
        .await?
    } else {
        ProjectPythonRequest::from_request(
            python_request,
            Some(project.workspace()),
            &groups,
            project_dir,
            config_discovery,
        )
        .await?
    };
    let interpreter = ProjectInterpreter::discover(
        ProjectEnvironmentTarget::from(project.workspace()),
        project_python,
        &client_builder,
        python_preference,
        None,
        python_downloads,
        &install_mirrors,
        ProjectEnvironmentPolicy::Optional,
        ActiveEnvironment::Ignore,
        cache,
        printer,
    )
    .await?
    .into_interpreter();

    // 4. Determine lock mode from `--locked` / `--frozen` / default write.
    let mode = if let Some(frozen_source) = frozen {
        LockMode::Frozen(frozen_source.into())
    } else if let LockCheck::Enabled(lock_check_source) = lock_check {
        LockMode::Locked(&interpreter, lock_check_source)
    } else {
        LockMode::Write(&interpreter)
    };

    // 5. Execute the lock operation (resolve / read the lockfile).
    let outcome = match Box::pin(
        LockOperation::new(
            mode,
            &settings,
            &client_builder,
            &state,
            Box::new(DefaultResolveLogger),
            &concurrency,
            cache,
            workspace_cache,
            printer,
            preview,
        )
        .execute(lock_target),
    )
    .await
    {
        Ok(result) => result,
        Err(err @ LockError::LockMismatch { .. }) => {
            writeln!(printer.stderr(), "{}", err.to_string().bold())?;
            return Ok(ExitStatus::Failure);
        }
        Err(err) => return Err(UvError::from(err).into()),
    };

    let lock = outcome.lock();

    // 6. Compute marker environment and tags for the target platform.
    let marker_env = resolution_markers(None, Some(&target_triple), &interpreter);
    let tags = resolution_tags(None, Some(&target_triple), &interpreter)?;

    // 7. Validate the target platform against the lock's supported environments.
    let environments = lock.supported_environments();
    if !environments.is_empty()
        && !environments
            .iter()
            .any(|env| env.evaluate(&marker_env, &[]))
    {
        bail!(
            "target platform not listed in `tool.uv.environments`; \
             add this environment to `tool.uv.environments` to support cross-platform downloads"
        );
    }

    // Build an InstallTarget covering the full workspace so all packages are included.
    let install_target = make_install_target(&project, lock);

    // Validate extras, groups, and conflict sets before materializing — mirrors `uv sync` /
    // `uv export` so a typo'd `--extra foo` or a configured conflict fails loudly here
    // instead of silently producing an empty or invalid wheelhouse.
    detect_conflicts(&install_target, &extras, &groups)?;
    install_target.validate_extras(&extras)?;
    install_target.validate_groups(&groups)?;

    // 8. Convert the lock to a Resolution for the target platform.
    let install_options = InstallOptions::default();
    let resolution = install_target.to_resolution(
        &marker_env,
        &tags,
        &extras,
        &groups,
        &settings.build_options,
        &install_options,
    )?;

    // 9. Build the artifact download client.
    let index_locations = &settings.index_locations;
    let index_strategy = settings.index_strategy;
    let keyring_provider = settings.keyring_provider;
    let client_builder = client_builder.clone().keyring(keyring_provider);

    // Populate credentials from the target — `uv.lock` does not persist plaintext creds,
    // so under `--frozen` we rely on `pyproject.toml` (`tool.uv.sources`, direct-URL deps,
    // `--index` auth) to hydrate the client before any request goes out.
    store_credentials_from_target(install_target, &client_builder)?;

    let client = RegistryClientBuilder::new(client_builder.clone(), cache.clone())
        .index_locations(index_locations.clone())
        .index_strategy(index_strategy)
        .markers(interpreter.markers())
        .platform(interpreter.platform())
        .build()?;
    let client = Arc::new(client);

    // 10. Ensure the output directory exists.
    fs_err::create_dir_all(&output_dir)?;

    // 11. Walk the resolution and spawn per-artifact download tasks onto a JoinSet.
    //     Downloads run in parallel, gated by `concurrency.downloads_semaphore` to mirror
    //     the rate-limiting behaviour of `uv sync`'s preparer. Local copy/link and skip
    //     arms run inline because they don't issue network requests.
    let reporter = Arc::new(DownloadProjectReporter::new(printer));

    let mut report = DownloadReport::default();
    let root_name = project
        .workspace()
        .pyproject_toml()
        .project
        .as_ref()
        .map(|p| &p.name);
    let semaphore = concurrency.downloads_semaphore.clone();
    let mut tasks: JoinSet<Result<MaterializeOutcome>> = JoinSet::new();

    for (resolved, hashes) in resolution.hashes() {
        let ResolvedDist::Installable { dist, .. } = resolved else {
            continue;
        };
        match dist.as_ref() {
            Dist::Built(BuiltDist::Registry(built)) => {
                let wheel = built.best_wheel();
                let url = if let Some(route) = index_locations.proxy_route_for(&wheel.index) {
                    route.artifact_url_for_request(&wheel.file.location)?
                } else {
                    wheel.file.location.to_url()?
                };
                let filename = sanitize_artifact_filename(wheel.file.filename.as_ref())?.to_owned();
                let dst = output_dir.join(&filename);
                // Prefer the per-file hashes published on the index; fall back to the
                // lock-level hashes (both are authoritative for registry wheels).
                let expected: Vec<HashDigest> = if wheel.file.hashes.is_empty() {
                    hashes.to_vec()
                } else {
                    wheel.file.hashes.to_vec()
                };
                spawn_download(
                    &mut tasks, &client, &semaphore, &reporter, filename, url, dst, expected,
                );
            }
            Dist::Built(BuiltDist::DirectUrl(direct)) => {
                let filename = sanitize_artifact_filename(&direct.filename.to_string())?.to_owned();
                let dst = output_dir.join(&filename);
                let url = (*direct.location).clone();
                let expected: Vec<HashDigest> = hashes.to_vec();
                spawn_download(
                    &mut tasks, &client, &semaphore, &reporter, filename, url, dst, expected,
                );
            }
            Dist::Built(BuiltDist::Path(local)) => {
                let dst = output_dir.join(local.filename.to_string());
                report.record(copy_or_link(&local.install_path, &dst)?);
            }
            Dist::Built(BuiltDist::GitPath(git)) => {
                warn_user!(
                    "Skipping git source `{}` (not materialized into --output-dir)",
                    git.filename.name
                );
            }
            Dist::Source(SourceDist::Registry(source)) => {
                let url = if let Some(route) = index_locations.proxy_route_for(&source.index) {
                    route.artifact_url_for_request(&source.file.location)?
                } else {
                    source.file.location.to_url()?
                };
                let filename =
                    sanitize_artifact_filename(source.file.filename.as_ref())?.to_owned();
                let dst = output_dir.join(&filename);
                let expected: Vec<HashDigest> = if source.file.hashes.is_empty() {
                    hashes.to_vec()
                } else {
                    source.file.hashes.to_vec()
                };
                spawn_download(
                    &mut tasks, &client, &semaphore, &reporter, filename, url, dst, expected,
                );
            }
            Dist::Source(SourceDist::DirectUrl(direct)) => {
                let raw = direct
                    .filename()
                    .ok()
                    .map(|f: std::borrow::Cow<'_, str>| f.into_owned())
                    .unwrap_or_else(|| format!("{}.{}", direct.name, direct.ext));
                let filename = sanitize_artifact_filename(&raw)?.to_owned();
                let dst = output_dir.join(&filename);
                let url = (*direct.location).clone();
                let expected: Vec<HashDigest> = hashes.to_vec();
                spawn_download(
                    &mut tasks, &client, &semaphore, &reporter, filename, url, dst, expected,
                );
            }
            Dist::Source(SourceDist::GitDirectory(git)) => {
                warn_user!(
                    "Skipping git source `{}` (not materialized into --output-dir)",
                    git.name
                );
            }
            Dist::Source(SourceDist::GitPath(git)) => {
                warn_user!(
                    "Skipping git source `{}` (not materialized into --output-dir)",
                    git.name
                );
            }
            Dist::Source(SourceDist::Path(path)) => {
                warn_user!(
                    "Skipping local path source `{}` (not materialized into --output-dir)",
                    path.name
                );
            }
            Dist::Source(SourceDist::Directory(dir)) => {
                // Suppress the warning for the root project and virtual workspace members;
                // they are expected to be skipped.
                let is_root = root_name.is_some_and(|n| n == &dir.name);
                let is_virtual = dir.r#virtual.unwrap_or(false);
                if !is_root && !is_virtual {
                    warn_user!(
                        "Skipping local/editable source `{}` (not materialized into --output-dir)",
                        dir.name
                    );
                }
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

    // 12. Print a summary. `already_existed` counts artifacts that were present
    // from a previous run and left untouched; dependencies that cannot be
    // materialized (git, local path, workspace members) surface their own
    // `Skipping ...` warnings above and are not included in either count.
    writeln!(
        printer.stderr(),
        "Downloaded {} package{} ({} already existed) to {}",
        report.written,
        if report.written == 1 { "" } else { "s" },
        report.already_existed,
        output_dir.display().cyan(),
    )?;

    Ok(ExitStatus::Success)
}

/// Build an [`InstallTarget`] for the download command.
///
/// Always targets the full workspace for [`VirtualProject::Project`] (equivalent
/// to `uv sync --all-packages`) because a wheelhouse is typically populated
/// across all members.
fn make_install_target<'a>(project: &'a VirtualProject, lock: &'a Lock) -> InstallTarget<'a> {
    match project {
        VirtualProject::Project(p) => InstallTarget::Workspace {
            workspace: p.workspace(),
            project_name: Some(p.project_name()),
            lock,
        },
        VirtualProject::NonProject(workspace) => {
            InstallTarget::NonProjectWorkspace { workspace, lock }
        }
    }
}

/// Outcome of materializing a single artifact.
#[derive(Clone, Copy)]
enum MaterializeOutcome {
    Written,
    /// The target file was already present from a previous run.
    AlreadyExisted,
}

/// Summary of a download run.
#[derive(Default)]
struct DownloadReport {
    written: usize,
    already_existed: usize,
}

impl DownloadReport {
    fn record(&mut self, outcome: MaterializeOutcome) {
        match outcome {
            MaterializeOutcome::Written => self.written += 1,
            MaterializeOutcome::AlreadyExisted => self.already_existed += 1,
        }
    }
}

/// Spawn a streaming download task onto `tasks`, gated by `semaphore`.
#[expect(clippy::too_many_arguments)]
fn spawn_download(
    tasks: &mut JoinSet<Result<MaterializeOutcome>>,
    client: &Arc<RegistryClient>,
    semaphore: &Arc<Semaphore>,
    reporter: &Arc<DownloadProjectReporter>,
    name: String,
    url: SafeUrl,
    dst: PathBuf,
    expected: Vec<HashDigest>,
) {
    let client = Arc::clone(client);
    let semaphore = Arc::clone(semaphore);
    let reporter = Arc::clone(reporter);
    tasks.spawn(async move {
        // `concurrency.downloads_semaphore` is constructed once in `Concurrency::new`
        // and lives for the duration of the command; it is not expected to close.
        // Surface the close as a real error rather than silently bypassing the
        // rate limit if a future refactor ever triggers it.
        let _permit = semaphore
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("downloads semaphore was unexpectedly closed"))?;
        if let Some(outcome) = existing_download_outcome(&dst)? {
            return Ok(outcome);
        }
        if url.scheme() == "file" {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("invalid file path in artifact URL: {url}"))?;
            return copy_or_link(&path, &dst);
        }
        let progress_id = reporter.on_download_start();
        let outcome =
            download_to(&client, &reporter, progress_id, name, url, &dst, &expected).await?;
        Ok(outcome)
    });
}

/// RAII guard over a `.partial-<nonce>` file.
///
/// Removes the partial file when dropped — including when a spawned task is
/// cancelled mid-download via `JoinSet::abort_all()`. Without this guard, an
/// aborted task leaves its partial behind because the explicit cleanup branches
/// in `download_to` never run once the future is dropped at an `.await` point.
///
/// After a successful rename the partial path no longer exists, so the drop-time
/// `remove_file` call is a harmless no-op.
struct PartialFile(PathBuf);

impl PartialFile {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        let _ = fs_err::remove_file(&self.0);
    }
}

/// Stream a remote URL directly to `dst`, verifying hashes when present.
///
/// The response body is chunked to disk via `bytes_stream()` so we never hold the
/// full artifact in memory; hashes are updated incrementally as each chunk arrives.
/// Bytes land in a `.partial-<nonce>` sibling first and are renamed on success. A
/// [`PartialFile`] RAII guard removes the partial on any early return — including
/// async cancellation — and becomes a no-op once the file has been renamed.
async fn download_to(
    client: &RegistryClient,
    reporter: &DownloadProjectReporter,
    progress_id: usize,
    name: String,
    url: SafeUrl,
    dst: &Path,
    expected_hashes: &[HashDigest],
) -> Result<MaterializeOutcome> {
    let partial =
        PartialFile(dst.with_extension(format!("partial-{}", Uuid::new_v4().as_simple())));

    let response = client
        .uncached_client(&url)
        .get(url.clone())
        .send()
        .await
        .map_err(|err| anyhow::anyhow!("failed to fetch `{url}`: {err}"))?;

    let status = response.status();
    if !status.is_success() {
        bail!("failed to fetch `{url}`: HTTP {status}");
    }

    // Open the per-artifact progress bar once the server commits to a `Content-Length`
    // (missing for chunked/compressed responses leaves a spinner).
    let size = response.content_length();
    reporter.on_download_response(progress_id, name, size);

    let mut hashers: Vec<Hasher> = expected_hashes
        .iter()
        .map(|hash| Hasher::from(hash.algorithm()))
        .collect();

    let mut file = fs_err::tokio::File::create(partial.path())
        .await
        .map_err(|err| anyhow::anyhow!("failed to create `{}`: {err}", partial.path().display()))?;

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|err| anyhow::anyhow!("failed to read body of `{url}`: {err}"))?;
        for hasher in &mut hashers {
            hasher.update(&chunk);
        }
        file.write_all(&chunk).await.map_err(|err| {
            anyhow::anyhow!("failed to write `{}`: {err}", partial.path().display())
        })?;
        reporter.on_download_progress(progress_id, chunk.len() as u64);
    }

    file.flush()
        .await
        .map_err(|err| anyhow::anyhow!("failed to flush `{}`: {err}", partial.path().display()))?;
    drop(file);

    // Verify hashes before renaming.
    for (expected, hasher) in expected_hashes.iter().zip(hashers) {
        let actual: uv_pypi_types::HashDigest = hasher.into();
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

    fs_err::rename(partial.path(), dst)
        .map_err(|err| anyhow::anyhow!("failed to finalize `{}`: {err}", dst.display()))?;

    reporter.on_download_complete(progress_id);

    Ok(MaterializeOutcome::Written)
}

/// Return an existing artifact outcome before creating any download progress.
///
/// Only a regular file counts as already materialized. Directories, symlinks, or
/// other entries are errors so we don't silently skip an invalid destination.
fn existing_download_outcome(dst: &Path) -> Result<Option<MaterializeOutcome>> {
    match fs_err::symlink_metadata(dst) {
        Ok(metadata) if metadata.is_file() => Ok(Some(MaterializeOutcome::AlreadyExisted)),
        Ok(_) => bail!(
            "refusing to overwrite non-file entry at `{}`",
            dst.display()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(anyhow::anyhow!("failed to stat `{}`: {err}", dst.display())),
    }
}

/// Accept an artifact filename only if it is a single harmless path segment.
///
/// Direct URL sources derive their filename from the (percent-decoded) last path segment
/// of the remote URL. That segment can in principle contain path separators or traversal
/// markers if the URL is malicious or malformed; joining such a name onto `--output-dir`
/// would let us write outside the requested directory.
fn sanitize_artifact_filename(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        bail!("refusing to materialize artifact with empty or traversal filename: `{raw}`");
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        bail!("refusing to materialize artifact with path separator in filename: `{raw}`");
    }
    // NUL bytes are silently truncated by Windows and rejected by Unix `open(2)` with a
    // less-than-obvious `EINVAL`. Catch them here with a clear message instead.
    if trimmed.contains('\0') {
        bail!("refusing to materialize artifact with NUL byte in filename: `{raw}`");
    }
    Ok(trimmed)
}

/// Hard-link or copy a local path artifact into the output directory.
///
/// `hard_link` is atomic; the `fs_err::copy` fallback writes through a
/// `.partial-<uuid>` sibling and renames on success so an interrupted copy
/// never leaves a half-written file at `dst`. Together with that invariant a
/// regular file at `dst` is treated as already-materialized without rehashing.
fn copy_or_link(src: &Path, dst: &Path) -> Result<MaterializeOutcome> {
    match fs_err::symlink_metadata(dst) {
        Ok(metadata) if metadata.is_file() => {
            return Ok(MaterializeOutcome::AlreadyExisted);
        }
        Ok(_) => bail!(
            "refusing to overwrite non-file entry at `{}`",
            dst.display()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(anyhow::anyhow!("failed to stat `{}`: {err}", dst.display()));
        }
    }
    if let Err(_link_err) = fs_err::hard_link(src, dst) {
        warn!(
            "hard_link {} -> {} failed; copying instead",
            src.display(),
            dst.display()
        );
        let partial =
            PartialFile(dst.with_extension(format!("partial-{}", Uuid::new_v4().as_simple())));
        fs_err::copy(src, partial.path()).map_err(|copy_err| {
            anyhow::anyhow!(
                "failed to copy `{}` to `{}`: {copy_err}",
                src.display(),
                partial.path().display(),
            )
        })?;
        fs_err::rename(partial.path(), dst)
            .map_err(|err| anyhow::anyhow!("failed to finalize `{}`: {err}", dst.display()))?;
    }
    Ok(MaterializeOutcome::Written)
}

#[cfg(test)]
mod tests {
    use super::sanitize_artifact_filename;

    #[test]
    fn sanitize_accepts_normal_filenames() {
        assert_eq!(
            sanitize_artifact_filename("iniconfig-2.0.0-py3-none-any.whl").unwrap(),
            "iniconfig-2.0.0-py3-none-any.whl",
        );
        assert_eq!(
            sanitize_artifact_filename("  foo-1.0.tar.gz  ").unwrap(),
            "foo-1.0.tar.gz",
        );
    }

    #[test]
    fn sanitize_rejects_path_separators() {
        assert!(sanitize_artifact_filename("../secret.whl").is_err());
        assert!(sanitize_artifact_filename("dir/inner.whl").is_err());
        assert!(sanitize_artifact_filename("dir\\inner.whl").is_err());
    }

    #[test]
    fn sanitize_rejects_empty_and_dot_filenames() {
        assert!(sanitize_artifact_filename("").is_err());
        assert!(sanitize_artifact_filename("   ").is_err());
        assert!(sanitize_artifact_filename(".").is_err());
        assert!(sanitize_artifact_filename("..").is_err());
    }

    #[test]
    fn sanitize_rejects_nul_byte() {
        assert!(sanitize_artifact_filename("foo\0.whl").is_err());
        assert!(sanitize_artifact_filename("\0").is_err());
    }
}

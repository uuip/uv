use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt::Write;
use std::io;
use std::iter::once;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use futures::StreamExt;
use owo_colors::OwoColorize;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;
use uuid::Uuid;

use uv_cache::Cache;
use uv_client::{BaseClientBuilder, RegistryClient, RegistryClientBuilder, RetryState};
use uv_configuration::{
    ActiveEnvironment, Concurrency, DependencyGroups, DependencyGroupsWithDefaults,
    ExtrasSpecification, InstallOptions, PlatformOs, TargetTriple,
};
use uv_distribution_types::{
    BuiltDist, CanonicalFileLocation, Dist, IndexUrl, RemoteSource, Resolution, ResolvedDist,
    SourceDist,
};
use uv_extract::hash::{HashReader, Hasher};
use uv_fs::is_same_file_allow_missing;
use uv_lock::Lock;
use uv_normalize::{DefaultExtras, PackageName};
use uv_platform_tags::Arch;
use uv_preview::Preview;
use uv_pypi_types::HashDigest;
use uv_python_discovery::{ConfigDiscovery, ProjectPythonRequest};
use uv_python_types::{
    ImplementationName, PythonArchitecture, PythonDownloadRequest, PythonDownloads,
    PythonPreference, PythonRequest, VersionRequest,
};
use uv_redacted::SafeUrl;
use uv_settings::PythonInstallMirrors;
use uv_warnings::warn_user;
use uv_workspace::{DiscoveryOptions, MemberDiscovery, WorkspaceCache};

use uv_command_support::{ExitStatus, Printer, UvError};
use uv_dispatch::UniversalState;
use uv_environment_operations::install_target::{InstallTarget, PackageSelection};
use uv_environment_operations::{
    ProjectEnvironmentPolicy, ProjectEnvironmentTarget, ProjectInterpreter, detect_conflicts,
    store_credentials_from_target,
};
use uv_lock_operations::{DiscoveredProject, LockError, LockMode, LockOperation, LockTarget};
use uv_resolve_operations::loggers::DefaultResolveLogger;
use uv_resolve_operations::{resolution_markers, resolution_tags};
use uv_settings::{FrozenSource, LockCheck, ResolverSettings};

use crate::download_reporter::DownloadProjectReporter;
use uv_configuration::resolve_python_platform;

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
    python_platform: Option<TargetTriple>,
    platform: Option<PlatformOs>,
    machine: Option<Arch>,
    glibc: Option<(u16, u16)>,
    implementation: Option<ImplementationName>,
    all_packages: bool,
    package: Vec<PackageName>,
    python: Option<String>,
    install_mirrors: PythonInstallMirrors,
    python_preference: PythonPreference,
    python_arch: Option<PythonArchitecture>,
    python_downloads: PythonDownloads,
    settings: ResolverSettings,
    client_builder: BaseClientBuilder<'_>,
    concurrency: Concurrency,
    config_discovery: ConfigDiscovery,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
    printer: Printer,
    preview: Preview,
    allow_preview_downgrade: bool,
) -> Result<ExitStatus> {
    let python_platform = resolve_python_platform(python_platform, platform, machine, glibc, None)
        .map_err(anyhow::Error::msg)?;
    let selected_package = match package.as_slice() {
        [name] if frozen.is_none() => Some(name),
        _ => None,
    };
    let source = DiscoveredProject::discover(
        project_dir,
        &DiscoveryOptions {
            members: if frozen.is_some() {
                MemberDiscovery::Existing
            } else {
                MemberDiscovery::All
            },
            ..DiscoveryOptions::default()
        },
        selected_package,
        frozen,
        preview,
        cache,
        workspace_cache,
    )
    .await?;
    let project_name = match &source {
        DiscoveredProject::Manifest(project) => {
            if frozen.is_none() {
                for name in &package {
                    if !project.workspace().packages().contains_key(name) {
                        bail!("Package {name} not found in workspace");
                    }
                }
            }
            project.project_name().cloned()
        }
        DiscoveredProject::Lockfile(workspace) => {
            workspace.validate_packages(&package)?;
            workspace.current_project(project_dir).cloned()
        }
    };
    let frozen_lock = if let DiscoveredProject::Manifest(project) = &source
        && let Some(frozen_source) = frozen
    {
        Some(
            LockTarget::from(project.workspace())
                .read_frozen(frozen_source.into())
                .await
                .map_err(UvError::from)?,
        )
    } else {
        None
    };
    let selected_project = match package.as_slice() {
        [name] => Some(name),
        _ => project_name.as_ref(),
    };
    let groups = match &source {
        DiscoveredProject::Manifest(project) => {
            let locked_defaults = match (&frozen_lock, package.as_slice()) {
                (Some(lock), [name]) => lock.member_default_groups(name),
                _ => None,
            };
            groups.with_defaults(match locked_defaults {
                Some(defaults) => defaults,
                None => project.default_groups()?,
            })
        }
        DiscoveredProject::Lockfile(workspace) => {
            workspace.resolve_groups(&groups, selected_project)?
        }
    };
    let extras = extras.with_defaults(DefaultExtras::default());
    let python_request = python.as_deref().map(PythonRequest::parse);
    let (environment_target, mut project_python) = match &source {
        DiscoveredProject::Manifest(project) => {
            let workspace = project.workspace();
            let project_python = if let Some(lock) = &frozen_lock
                && lock.member_group_metadata().is_some()
            {
                ProjectPythonRequest::from_requirements(
                    python_request,
                    Some(workspace.install_path().as_path()),
                    Some(
                        make_install_target(
                            &source,
                            project_name.as_ref(),
                            lock,
                            all_packages,
                            &package,
                        )
                        .python_requirement(&groups)?,
                    ),
                    project_dir,
                    config_discovery,
                )
                .await?
            } else {
                ProjectPythonRequest::from_request(
                    python_request,
                    Some(workspace),
                    &groups,
                    project_dir,
                    config_discovery,
                )
                .await?
            };
            (ProjectEnvironmentTarget::from(workspace), project_python)
        }
        DiscoveredProject::Lockfile(workspace) => {
            let target = make_install_target(
                &source,
                project_name.as_ref(),
                workspace.lock(),
                all_packages,
                &package,
            );
            validate_install_target(target, &extras, &groups)?;
            let project_python = ProjectPythonRequest::from_requirements(
                python_request,
                Some(workspace.root()),
                Some(target.python_requirement(&groups)?),
                project_dir,
                config_discovery,
            )
            .await?;
            (
                ProjectEnvironmentTarget::Lockfile {
                    root: workspace.root(),
                    lock: workspace.lock(),
                },
                project_python,
            )
        }
    };
    project_python.python_request = with_implementation(
        project_python.python_request.take(),
        implementation,
        python.is_some(),
    )?;
    let interpreter = ProjectInterpreter::discover(
        environment_target,
        project_python,
        &client_builder,
        python_preference,
        python_arch,
        python_downloads,
        &install_mirrors,
        ProjectEnvironmentPolicy::Optional,
        ActiveEnvironment::Ignore,
        cache,
        printer,
    )
    .await?
    .into_interpreter();
    if let Some(implementation) = implementation
        && !interpreter.matches_implementation(implementation)
    {
        bail!("The selected interpreter does not match --implementation {implementation}");
    }
    let python_platform = if python_platform.is_some() {
        python_platform
    } else {
        resolve_python_platform(None, platform, machine, glibc, Some(interpreter.platform()))
            .map_err(anyhow::Error::msg)?
    };

    let resolved_lock;
    let lock = match &source {
        DiscoveredProject::Lockfile(workspace) => workspace.lock(),
        DiscoveredProject::Manifest(project) => {
            resolved_lock = if let Some(lock) = frozen_lock {
                lock
            } else {
                let state = UniversalState::default();
                let mode = if let LockCheck::Enabled(source) = lock_check {
                    LockMode::Locked(&interpreter, source)
                } else {
                    LockMode::Write(&interpreter)
                };
                match Box::pin(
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
                    .with_preview_downgrade(allow_preview_downgrade)
                    .execute(LockTarget::from(project.workspace())),
                )
                .await
                {
                    Ok(result) => result.into_lock(),
                    Err(err @ LockError::LockMismatch { .. }) => {
                        writeln!(printer.stderr(), "{}", err.to_string().bold())?;
                        return Ok(ExitStatus::Failure);
                    }
                    Err(err) => return Err(UvError::from(err).into()),
                }
            };
            &resolved_lock
        }
    };

    if !lock
        .requires_python()
        .contains(interpreter.python_version())
    {
        bail!(
            "Python {} does not satisfy the lockfile's Python requirement: {}",
            interpreter.python_version(),
            lock.requires_python(),
        );
    }

    // Compute marker environment and tags for the target platform.
    let marker_env = resolution_markers(None, python_platform.as_ref(), &interpreter);
    let tags = resolution_tags(None, python_platform.as_ref(), &interpreter)?;

    // Validate the target platform against the lock's supported environments.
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

    // Apply the same selection to validation and artifact resolution.
    let install_target =
        make_install_target(&source, project_name.as_ref(), lock, all_packages, &package);

    if matches!(source, DiscoveredProject::Manifest(_)) {
        validate_install_target(install_target, &extras, &groups)?;
    }

    // Convert the lock to a Resolution for the target platform.
    let install_options = InstallOptions::default();
    let resolution = install_target.to_resolution(
        &marker_env,
        &tags,
        &extras,
        &groups,
        &settings.build_options,
        &install_options,
    )?;

    // Build the artifact download client.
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

    let artifacts = prepare_artifacts(&resolution, &output_dir, selected_project)?;

    // Ensure the output directory exists.
    fs_err::create_dir_all(&output_dir)?;
    validate_artifact_filenames(&artifacts, &output_dir)?;

    // Walk the resolution and spawn per-artifact download tasks onto a JoinSet.
    //     Downloads run in parallel, gated by `concurrency.downloads_semaphore` to mirror
    //     the rate-limiting behaviour of `uv sync`'s preparer. Local copy/link and skip
    //     arms run inline because they don't issue network requests.
    let reporter = Arc::new(DownloadProjectReporter::new(printer));

    let mut report = DownloadReport::default();
    let semaphore = concurrency.downloads_semaphore.clone();
    let mut tasks: JoinSet<Result<MaterializeOutcome>> = JoinSet::new();

    for artifact in artifacts {
        match &artifact.source {
            ArtifactSource::Path { path, url } => {
                let outcome = if let Some(outcome) =
                    existing_download_outcome(&artifact.destination)?
                {
                    outcome
                } else {
                    materialize_local_artifact(path, url, &artifact.destination, &artifact.hashes)
                        .await?
                };
                report.record(outcome);
            }
            ArtifactSource::Registry { .. } | ArtifactSource::Url(_) => {
                spawn_download(&mut tasks, &client, &semaphore, &reporter, artifact);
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

    // Print a summary. `already_existed` counts artifacts that were present
    // from a previous run and left untouched; dependencies that cannot be
    // materialized (git, local path, workspace members) surface their own
    // `Skipping ...` warnings above and are not included in either count.
    writeln!(
        printer.stderr(),
        "Downloaded {} artifact{} ({} already existed) to {}",
        report.written,
        if report.written == 1 { "" } else { "s" },
        report.already_existed,
        output_dir.display().cyan(),
    )?;

    Ok(ExitStatus::Success)
}

/// A selected file and its materialization inputs, shared by validation and execution.
struct DownloadArtifact {
    filename: String,
    destination: PathBuf,
    source: ArtifactSource,
    hashes: Vec<HashDigest>,
}

fn validate_artifact_filenames(artifacts: &[DownloadArtifact], output_dir: &Path) -> Result<()> {
    if artifacts.len() < 2 {
        return Ok(());
    }

    let candidates: Vec<_> = if artifacts
        .iter()
        .any(|artifact| !artifact.filename.is_ascii())
    {
        // Unicode names can alias ASCII names and the equivalence depends on the filesystem.
        artifacts.iter().collect()
    } else {
        let mut folded = FxHashMap::<String, Vec<_>>::default();
        for artifact in artifacts {
            folded
                .entry(artifact.filename.to_ascii_lowercase())
                .or_default()
                .push(artifact);
        }
        folded
            .into_values()
            .filter(|group| group.len() > 1)
            .flatten()
            .collect()
    };
    if candidates.is_empty() {
        return Ok(());
    }

    let mut all_exist = true;
    for artifact in &candidates {
        if existing_download_outcome(&artifact.destination)?.is_none() {
            all_exist = false;
            break;
        }
    }

    if all_exist {
        // Exact directory entries are distinct even when they are hardlinks to the same file.
        let names = fs_err::read_dir(output_dir)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<FxHashSet<_>>>()?;
        if candidates
            .iter()
            .all(|artifact| names.contains(OsStr::new(&artifact.filename)))
        {
            return Ok(());
        }
        let paths = candidates
            .iter()
            .map(|artifact| fs_err::canonicalize(&artifact.destination))
            .collect::<io::Result<Vec<_>>>()?;
        let mut seen = FxHashSet::default();
        for path in &paths {
            // Linux realpath can preserve the spelling of aliases on case-insensitive mounts.
            if !seen.insert(path)
                || (!path.file_name().is_some_and(|name| names.contains(name))
                    && paths.iter().any(|other| {
                        other != path && is_same_file_allow_missing(path, other) == Some(true)
                    }))
            {
                bail!("selected artifact filenames collide on the destination filesystem");
            }
        }
    } else {
        let probe = tempfile::tempdir_in(output_dir)?;
        for artifact in candidates {
            match fs_err::File::create_new(probe.path().join(&artifact.filename)) {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    bail!("selected artifact filenames collide on the destination filesystem");
                }
                Err(err) => {
                    return Err(artifact_destination_error(
                        "probe",
                        &artifact.destination,
                        &err,
                    ));
                }
            }
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum ArtifactSource {
    Registry {
        index: IndexUrl,
        location: CanonicalFileLocation,
    },
    Url(SafeUrl),
    Path {
        path: PathBuf,
        url: SafeUrl,
    },
}

fn prepare_artifacts(
    resolution: &Resolution,
    output_dir: &Path,
    selected_project: Option<&PackageName>,
) -> Result<Vec<DownloadArtifact>> {
    let mut filenames = FxHashMap::<String, usize>::default();
    let mut artifacts = Vec::<DownloadArtifact>::new();
    let mut duplicates = FxHashMap::<usize, Vec<_>>::default();
    for (resolved, locked_hashes) in resolution.hashes() {
        let ResolvedDist::Installable { dist, .. } = resolved else {
            continue;
        };
        let (filename, source, hashes) = match dist.as_ref() {
            Dist::Built(BuiltDist::Registry(built)) => {
                let wheel = built.best_wheel();
                // A Simple API download URL can have a different name from the wheel it serves.
                let filename = wheel
                    .file
                    .location
                    .to_url()
                    .ok()
                    .and_then(|url| {
                        let filename = url.filename().ok()?;
                        let candidate = filename.parse().ok()?;
                        (wheel.filename == candidate
                            && sanitize_artifact_filename(&filename).is_ok())
                        .then(|| filename.into_owned())
                    })
                    .unwrap_or_else(|| wheel.file.filename.to_string());
                let hashes = if wheel.file.hashes.is_empty() {
                    locked_hashes.to_vec()
                } else {
                    wheel.file.hashes.to_vec()
                };
                (
                    filename,
                    ArtifactSource::Registry {
                        index: wheel.index.clone(),
                        location: wheel.file.location.clone(),
                    },
                    hashes,
                )
            }
            Dist::Source(SourceDist::Registry(source)) => {
                let hashes = if source.file.hashes.is_empty() {
                    locked_hashes.to_vec()
                } else {
                    source.file.hashes.to_vec()
                };
                (
                    source.file.filename.to_string(),
                    ArtifactSource::Registry {
                        index: source.index.clone(),
                        location: source.file.location.clone(),
                    },
                    hashes,
                )
            }
            Dist::Built(BuiltDist::DirectUrl(direct)) => (
                direct.filename.to_string(),
                ArtifactSource::Url((*direct.location).clone()),
                locked_hashes.to_vec(),
            ),
            Dist::Source(SourceDist::DirectUrl(direct)) => {
                let filename = direct
                    .filename()
                    .map(Cow::into_owned)
                    .unwrap_or_else(|_| format!("{}.{}", direct.name, direct.ext));
                (
                    filename,
                    ArtifactSource::Url((*direct.location).clone()),
                    locked_hashes.to_vec(),
                )
            }
            Dist::Built(BuiltDist::Path(local)) => (
                local.filename.to_string(),
                ArtifactSource::Path {
                    path: local.install_path.to_path_buf(),
                    url: local.url.to_url(),
                },
                locked_hashes.to_vec(),
            ),
            Dist::Built(BuiltDist::GitPath(git)) => {
                warn_user!(
                    "Skipping git source `{}` (not materialized into --output-dir)",
                    git.filename.name
                );
                continue;
            }
            Dist::Source(SourceDist::GitDirectory(git)) => {
                warn_user!(
                    "Skipping git source `{}` (not materialized into --output-dir)",
                    git.name
                );
                continue;
            }
            Dist::Source(SourceDist::GitPath(git)) => {
                warn_user!(
                    "Skipping git source `{}` (not materialized into --output-dir)",
                    git.name
                );
                continue;
            }
            Dist::Source(SourceDist::Path(path)) => {
                warn_user!(
                    "Skipping local path source `{}` (not materialized into --output-dir)",
                    path.name
                );
                continue;
            }
            Dist::Source(SourceDist::Directory(dir)) => {
                if selected_project.is_none_or(|name| name != &dir.name)
                    && !dir.r#virtual.unwrap_or(false)
                {
                    warn_user!(
                        "Skipping local/editable source `{}` (not materialized into --output-dir)",
                        dir.name
                    );
                }
                continue;
            }
        };
        let filename = sanitize_artifact_filename(&filename)?.to_owned();
        if let Some(&index) = filenames.get(&filename) {
            duplicates.entry(index).or_default().push((source, hashes));
            continue;
        }
        filenames.insert(filename.clone(), artifacts.len());
        artifacts.push(DownloadArtifact {
            destination: output_dir.join(&filename),
            filename,
            source,
            hashes,
        });
    }
    for (index, artifact) in artifacts.iter_mut().enumerate() {
        if let Some(group) = duplicates.remove(&index) {
            merge_artifact_group(artifact, group)?;
        }
    }
    Ok(artifacts)
}

fn merge_artifact_group(
    artifact: &mut DownloadArtifact,
    mut pending: Vec<(ArtifactSource, Vec<HashDigest>)>,
) -> Result<()> {
    let mut matched_sources = Vec::new();

    // A source can supply another digest that proves equivalence with a later entry.
    while !pending.is_empty() {
        let Some(index) = pending.iter().position(|(source, hashes)| {
            once(&artifact.source)
                .chain(matched_sources.iter())
                .any(|known| known == source)
                || hashes.iter().any(|hash| artifact.hashes.contains(hash))
        }) else {
            bail!(
                "multiple selected artifacts have the same output filename: `{}`",
                artifact.filename
            );
        };
        let (source, hashes) = pending.remove(index);
        matched_sources.push(source);
        for hash in hashes {
            match artifact
                .hashes
                .iter()
                .find(|known| known.algorithm() == hash.algorithm())
            {
                Some(known) if known != &hash => {
                    bail!(
                        "conflicting {} hashes for selected artifact filename `{}`",
                        hash.algorithm(),
                        artifact.filename
                    );
                }
                Some(_) => {}
                None => artifact.hashes.push(hash),
            }
        }
    }
    Ok(())
}

/// Select dependencies using the shared workspace package selection rules.
fn make_install_target<'a>(
    source: &'a DiscoveredProject,
    project_name: Option<&'a PackageName>,
    lock: &'a Lock,
    all_packages: bool,
    package: &'a [PackageName],
) -> InstallTarget<'a> {
    let selection = PackageSelection::from_args(all_packages, package, project_name);
    match source {
        DiscoveredProject::Manifest(project) => {
            InstallTarget::from_project(project, lock, selection)
        }
        DiscoveredProject::Lockfile(workspace) => InstallTarget::Lockfile {
            root: workspace.root(),
            project_name,
            selection,
            lock,
        },
    }
}

fn validate_install_target(
    target: InstallTarget<'_>,
    extras: &ExtrasSpecification,
    groups: &DependencyGroupsWithDefaults,
) -> Result<()> {
    target.validate_extras(extras)?;
    target.validate_groups(groups)?;
    detect_conflicts(&target, extras, groups)?;
    Ok(())
}

/// Combine implementation selection with explicit requests and project version files.
fn with_implementation(
    request: Option<PythonRequest>,
    implementation: Option<ImplementationName>,
    explicit_python: bool,
) -> Result<Option<PythonRequest>> {
    let Some(implementation) = implementation else {
        return Ok(request);
    };
    let pyodide = PythonDownloadRequest::default().with_implementation(ImplementationName::Pyodide);
    let request = request.unwrap_or_default();
    if explicit_python && let Some(mut normalized) = PythonDownloadRequest::from_request(&request) {
        // The short Pyodide spelling must retain its explicit implementation constraint.
        if let PythonRequest::Implementation(selected)
        | PythonRequest::ImplementationVersion(selected, _) = &request
        {
            normalized.implementation = Some(*selected);
        }
        if !supports_implementation(&normalized, implementation) {
            bail!("Python request conflicts with --implementation {implementation}");
        }
    }
    let request = match request {
        PythonRequest::Default => PythonRequest::Implementation(implementation),
        PythonRequest::Any => {
            PythonRequest::ImplementationVersion(implementation, VersionRequest::Any)
        }
        PythonRequest::Version(version) => {
            PythonRequest::ImplementationVersion(implementation, version)
        }
        PythonRequest::Implementation(_) => PythonRequest::Implementation(implementation),
        PythonRequest::ImplementationVersion(_, version) => {
            PythonRequest::ImplementationVersion(implementation, version)
        }
        PythonRequest::Key(request)
            if !explicit_python
                && implementation != ImplementationName::Pyodide
                && request.platform() == pyodide.platform() =>
        {
            // A Pyodide key encodes the implementation in its platform.
            match request.version {
                Some(version) => PythonRequest::ImplementationVersion(implementation, version),
                None => PythonRequest::Implementation(implementation),
            }
        }
        PythonRequest::Key(request) => {
            let request = if implementation == ImplementationName::Pyodide {
                request.with_implementation(ImplementationName::CPython)
            } else {
                request
            };
            PythonRequest::Key(request.with_implementation(implementation))
        }
        request @ (PythonRequest::File(_)
        | PythonRequest::Directory(_)
        | PythonRequest::ExecutableName(_)) => request,
    };
    Ok(Some(request))
}

fn supports_implementation(
    request: &PythonDownloadRequest,
    implementation: ImplementationName,
) -> bool {
    match implementation {
        ImplementationName::Pyodide => {
            let pyodide =
                PythonDownloadRequest::default().with_implementation(ImplementationName::Pyodide);
            request.implementation.is_none_or(|selected| {
                (selected == ImplementationName::CPython
                    && request.os.is_some_and(|os| os.is_emscripten()))
                    || selected == ImplementationName::Pyodide
            }) && request.os.is_none_or(|os| Some(os) == pyodide.os)
                && request.arch.is_none_or(|arch| Some(arch) == pyodide.arch)
                && request.libc.is_none_or(|libc| Some(libc) == pyodide.libc)
        }
        ImplementationName::CPython | ImplementationName::PyPy | ImplementationName::GraalPy => {
            request
                .implementation
                .is_none_or(|selected| selected == implementation)
                && (implementation == ImplementationName::CPython
                    || request.os.is_none_or(|os| !os.is_emscripten()))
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

/// Spawn a streaming download task onto `tasks`, gated by `semaphore`.
fn spawn_download(
    tasks: &mut JoinSet<Result<MaterializeOutcome>>,
    client: &Arc<RegistryClient>,
    semaphore: &Arc<Semaphore>,
    reporter: &Arc<DownloadProjectReporter>,
    artifact: DownloadArtifact,
) {
    let client = Arc::clone(client);
    let semaphore = Arc::clone(semaphore);
    let reporter = Arc::clone(reporter);
    tasks.spawn(async move {
        let DownloadArtifact {
            filename: name,
            destination: dst,
            source,
            hashes: expected,
        } = artifact;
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
        let url = match source {
            ArtifactSource::Registry { index, location } => {
                registry_artifact_url(&client, &index, &location)?
            }
            ArtifactSource::Url(url) => url,
            ArtifactSource::Path { path, url } => {
                return materialize_local_artifact(&path, &url, &dst, &expected).await;
            }
        };
        if url.scheme() == "file" {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("invalid file path in artifact URL: {url}"))?;
            return materialize_local_artifact(&path, &url, &dst, &expected).await;
        }
        let progress_id = reporter.on_download_start();
        let outcome =
            download_to(&client, &reporter, progress_id, name, url, &dst, &expected).await?;
        Ok(outcome)
    });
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
    fs_err::rename(partial.path(), dst)
        .map_err(|err| artifact_destination_error("finalize", dst, &err))?;
    Ok(MaterializeOutcome::Written)
}

/// RAII guard over a `.partial-<nonce>` file.
///
/// Removes incomplete output on failure or async cancellation. After a successful
/// rename, the partial path no longer exists and cleanup is a no-op.
struct PartialFile(PathBuf);

impl PartialFile {
    fn create(dst: &Path) -> io::Result<(Self, fs_err::File)> {
        let path = dst.with_file_name(format!(".partial-{}", Uuid::new_v4().as_simple()));
        // Create the file and its cleanup guard without an intervening cancellation point.
        let file = fs_err::File::create_new(&path)?;
        Ok((Self(path), file))
    }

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
    let mut retry_state = RetryState::start(
        client.cached_client().uncached().retry_policy(),
        url.clone(),
    );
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

        // Verify hashes before renaming.
        verify_download_hashes(&url, expected_hashes, hashers)?;

        ensure_nonempty_artifact(&url, downloaded)?;
        fs_err::rename(partial.path(), dst)
            .map_err(|err| artifact_destination_error("finalize", dst, &err))?;

        reporter.on_download_complete(progress_id);

        return Ok(MaterializeOutcome::Written);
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
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(artifact_destination_error("stat", dst, &err)),
    }
}

fn artifact_destination_error(operation: &str, dst: &Path, err: &io::Error) -> anyhow::Error {
    if err.kind() == io::ErrorKind::InvalidFilename {
        anyhow::anyhow!(
            "artifact filename cannot be represented in the output directory: `{}`",
            dst.display()
        )
    } else {
        anyhow::anyhow!("failed to {operation} `{}`: {err}", dst.display())
    }
}

/// Accept an artifact filename only if it can be joined as one unchanged path component.
fn sanitize_artifact_filename(raw: &str) -> Result<&str> {
    if raw.contains('\0') {
        bail!("refusing to materialize artifact with NUL byte in filename: `{raw}`");
    }
    let mut components = Path::new(raw).components();
    if raw.contains('\\')
        || !matches!(components.next(), Some(Component::Normal(name)) if name == raw)
        || components.next().is_some()
    {
        bail!(
            "refusing to materialize artifact with filename that is not a single path component: `{raw}`"
        );
    }
    if cfg!(windows) && (raw.starts_with(' ') || raw.ends_with([' ', '.'])) {
        bail!(
            "refusing to materialize artifact with filename that Windows would normalize: `{raw}`"
        );
    }
    Ok(raw)
}

/// Hard-link or copy a local path artifact into the output directory.
///
/// `hard_link` is atomic; the `fs_err::copy` fallback writes through a
/// `.partial-<uuid>` sibling and renames on success so an interrupted copy
/// never leaves a half-written file at `dst`. Callers skip existing files and
/// reject other destination entries before calling this function.
fn copy_or_link(src: &Path, url: &SafeUrl, dst: &Path) -> Result<MaterializeOutcome> {
    let src = fs_err::canonicalize(src)?;
    ensure_nonempty_artifact(url, fs_err::metadata(&src)?.len())?;
    if let Err(_link_err) = fs_err::hard_link(&src, dst) {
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
        fs_err::rename(partial.path(), dst)
            .map_err(|err| artifact_destination_error("finalize", dst, &err))?;
    }
    Ok(MaterializeOutcome::Written)
}

#[cfg(test)]
mod tests {
    use super::{sanitize_artifact_filename, with_implementation};
    use uv_python_types::{ImplementationName, PythonRequest, VersionRequest};

    #[test]
    fn implementation_keeps_any_variant() -> anyhow::Result<()> {
        assert_eq!(
            with_implementation(
                Some(PythonRequest::Any),
                Some(ImplementationName::CPython),
                true
            )?,
            Some(PythonRequest::ImplementationVersion(
                ImplementationName::CPython,
                VersionRequest::Any
            ))
        );
        Ok(())
    }

    #[test]
    fn pyodide_accepts_cpython_emscripten_key() -> anyhow::Result<()> {
        let key = PythonRequest::parse("cpython-3.13.2-emscripten-wasm32-musl");
        assert_eq!(
            with_implementation(Some(key.clone()), Some(ImplementationName::Pyodide), true)?,
            Some(key)
        );
        Ok(())
    }

    #[test]
    fn pyodide_rejects_explicit_native_platform_key() {
        assert!(
            with_implementation(
                Some(PythonRequest::parse("any-3.13.2-linux-x86_64-gnu")),
                Some(ImplementationName::Pyodide),
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn pyodide_overrides_pinned_key_implementation() -> anyhow::Result<()> {
        let request = with_implementation(
            Some(PythonRequest::parse("pypy-3.13.2-any-any-any")),
            Some(ImplementationName::Pyodide),
            false,
        )?;
        assert_eq!(
            request,
            Some(PythonRequest::parse(
                "cpython-3.13.2-emscripten-wasm32-musl"
            ))
        );
        Ok(())
    }

    #[test]
    fn pypy_overrides_implicit_pyodide_key() -> anyhow::Result<()> {
        let key = PythonRequest::parse("cpython-3.11-emscripten-wasm32-musl");
        let implementation = Some(ImplementationName::PyPy);
        let expected = Some(PythonRequest::parse("pypy3.11"));

        assert_eq!(
            with_implementation(
                Some(PythonRequest::parse("pyodide3.11")),
                implementation,
                false,
            )?,
            expected
        );
        assert!(with_implementation(Some(key.clone()), implementation, true).is_err());
        assert_eq!(
            with_implementation(Some(key), implementation, false)?,
            expected
        );
        Ok(())
    }

    #[test]
    fn cpython_overrides_implicit_pyodide_key() -> anyhow::Result<()> {
        let key = PythonRequest::parse("cpython-3.13t-emscripten-wasm32-musl");
        let implementation = Some(ImplementationName::CPython);
        let expected = Some(PythonRequest::parse("cpython3.13t"));

        assert_eq!(
            with_implementation(
                Some(PythonRequest::parse("pyodide3.13t")),
                implementation,
                false,
            )?,
            expected
        );
        assert_eq!(
            with_implementation(Some(key.clone()), implementation, true)?,
            Some(key.clone())
        );
        assert_eq!(
            with_implementation(Some(key), implementation, false)?,
            expected
        );
        Ok(())
    }

    #[test]
    fn implementation_preserves_implicit_non_pyodide_emscripten_key() -> anyhow::Result<()> {
        let request = PythonRequest::parse("cpython-3.13-emscripten-wasm32-none");
        let result = with_implementation(
            Some(request.clone()),
            Some(ImplementationName::CPython),
            false,
        )?;
        let (PythonRequest::Key(expected), Some(PythonRequest::Key(actual))) = (request, result)
        else {
            anyhow::bail!("expected the Emscripten request to remain a key");
        };
        assert_eq!(actual.platform(), expected.platform());
        assert_eq!(actual.implementation, expected.implementation);
        assert_eq!(actual.version, expected.version);
        Ok(())
    }

    #[test]
    fn pyodide_rejects_explicit_cpython_version_in_both_forms() {
        assert!(
            with_implementation(
                Some(PythonRequest::parse("cpython3.13.2")),
                Some(ImplementationName::Pyodide),
                true,
            )
            .is_err()
        );
        assert!(
            with_implementation(
                Some(PythonRequest::parse("cpython-3.13.2-any-any-any")),
                Some(ImplementationName::Pyodide),
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn implementation_keeps_version() -> anyhow::Result<()> {
        assert_eq!(
            with_implementation(
                Some(PythonRequest::parse("3.12")),
                Some(ImplementationName::CPython),
                true
            )?,
            Some(PythonRequest::parse("cpython3.12"))
        );
        Ok(())
    }

    #[test]
    fn implementation_overrides_version_file_implementation() -> anyhow::Result<()> {
        assert_eq!(
            with_implementation(
                Some(PythonRequest::parse("pypy3.12")),
                Some(ImplementationName::CPython),
                false
            )?,
            Some(PythonRequest::parse("cpython3.12"))
        );
        assert!(
            with_implementation(
                Some(PythonRequest::parse("pypy3.12")),
                Some(ImplementationName::CPython),
                true,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn sanitize_accepts_normal_filenames() {
        assert_eq!(
            sanitize_artifact_filename("iniconfig-2.0.0-py3-none-any.whl").unwrap(),
            "iniconfig-2.0.0-py3-none-any.whl",
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn sanitize_preserves_whitespace() {
        assert_eq!(
            sanitize_artifact_filename("  foo-1.0.tar.gz  ").unwrap(),
            "  foo-1.0.tar.gz  ",
        );
    }

    #[test]
    fn sanitize_rejects_path_separators() {
        assert!(sanitize_artifact_filename("../secret.whl").is_err());
        assert!(sanitize_artifact_filename("dir/inner.whl").is_err());
        assert!(sanitize_artifact_filename("dir\\inner.whl").is_err());
        assert!(sanitize_artifact_filename("file.whl/").is_err());
        assert!(sanitize_artifact_filename("file.whl/.").is_err());
        assert!(sanitize_artifact_filename("/file.whl").is_err());
    }

    #[test]
    fn sanitize_rejects_empty_and_dot_filenames() {
        assert!(sanitize_artifact_filename("").is_err());
        assert!(sanitize_artifact_filename(".").is_err());
        assert!(sanitize_artifact_filename("..").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn sanitize_rejects_windows_drive_prefix() {
        assert!(sanitize_artifact_filename("C:file.whl").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn sanitize_rejects_names_windows_would_normalize() {
        assert!(sanitize_artifact_filename(" foo-1.0.tar.gz").is_err());
        assert!(sanitize_artifact_filename("foo-1.0.tar.gz ").is_err());
        assert!(sanitize_artifact_filename("foo-1.0.tar.gz.").is_err());
    }

    #[test]
    fn sanitize_rejects_nul_byte() {
        assert!(sanitize_artifact_filename("foo\0.whl").is_err());
        assert!(sanitize_artifact_filename("\0").is_err());
    }
}

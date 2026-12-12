use std::borrow::Cow;
use std::ffi::OsStr;
use std::io;
use std::iter::once;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};

use uv_distribution_types::{
    BuiltDist, CanonicalFileLocation, Dist, IndexUrl, RemoteSource, Resolution, ResolvedDist,
    SourceDist,
};
use uv_fs::is_same_file_allow_missing;
use uv_normalize::PackageName;
use uv_pypi_types::HashDigest;
use uv_redacted::SafeUrl;
use uv_warnings::warn_user;

/// A selected file and its materialization inputs, shared by validation and execution.
pub(super) struct DownloadArtifact {
    pub(super) filename: String,
    pub(super) destination: PathBuf,
    pub(super) source: ArtifactSource,
    pub(super) hashes: Vec<HashDigest>,
}

#[derive(PartialEq, Eq)]
pub(super) enum ArtifactSource {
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

/// Resolve duplicate filenames before creating the directory, then check aliases on its filesystem.
pub(super) fn prepare_artifacts(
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
            Dist::Built(BuiltDist::GitPath(_))
            | Dist::Source(SourceDist::GitDirectory(_) | SourceDist::GitPath(_)) => continue,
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
    fs_err::create_dir_all(output_dir)?;
    validate_artifact_filenames(&artifacts, output_dir)?;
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
        if !artifact_exists(&artifact.destination)? {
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

/// Only regular files count as existing artifacts. Refuse symlinks and other entries.
pub(super) fn artifact_exists(dst: &Path) -> Result<bool> {
    match fs_err::symlink_metadata(dst) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => bail!(
            "refusing to overwrite non-file entry at `{}`",
            dst.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(artifact_destination_error("stat", dst, &err)),
    }
}

pub(super) fn artifact_destination_error(
    operation: &str,
    dst: &Path,
    err: &io::Error,
) -> anyhow::Error {
    if err.kind() == io::ErrorKind::InvalidFilename {
        anyhow::anyhow!(
            "artifact filename cannot be represented in the output directory: `{}`",
            dst.display()
        )
    } else {
        anyhow::anyhow!("failed to {operation} `{}`: {err}", dst.display())
    }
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

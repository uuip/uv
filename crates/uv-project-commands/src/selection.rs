//! Project and dependency selection shared by sync and download.

use std::path::Path;

use anyhow::Result;

use uv_cache::Cache;
use uv_configuration::{DependencyGroupsWithDefaults, ExtrasSpecification};
use uv_environment_operations::detect_conflicts;
use uv_environment_operations::install_target::InstallTarget;
use uv_lock::Lock;
use uv_lock_operations::DiscoveredProject;
use uv_normalize::{DefaultGroups, PackageName};
use uv_preview::Preview;
use uv_settings::FrozenSource;
use uv_workspace::{DiscoveryOptions, MemberDiscovery, WorkspaceCache};

/// Frozen workspaces may omit member manifests. Select members from the lock in that case.
pub(crate) async fn discover_project(
    project_dir: &Path,
    packages: &[PackageName],
    frozen: Option<FrozenSource>,
    preview: Preview,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
) -> Result<DiscoveredProject> {
    let options = DiscoveryOptions {
        members: if frozen.is_some() {
            MemberDiscovery::Existing
        } else {
            MemberDiscovery::All
        },
        ..DiscoveryOptions::default()
    };
    let package = match packages {
        [name] if frozen.is_none() => Some(name),
        _ => None,
    };
    let source = DiscoveredProject::discover(
        project_dir,
        &options,
        package,
        frozen,
        preview,
        cache,
        workspace_cache,
    )
    .await?;
    if let DiscoveredProject::Lockfile(workspace) = &source {
        workspace.validate_packages(packages)?;
    }
    Ok(source)
}

/// Use the selected member's defaults for a single package, otherwise the current project's.
pub(crate) fn selected_project<'a>(
    packages: &'a [PackageName],
    current: Option<&'a PackageName>,
) -> Option<&'a PackageName> {
    match packages {
        [name] => Some(name),
        _ => current,
    }
}

pub(crate) fn locked_default_groups(
    lock: Option<&Lock>,
    packages: &[PackageName],
) -> Option<DefaultGroups> {
    match (lock, packages) {
        (Some(lock), [name]) => lock.member_default_groups(name),
        _ => None,
    }
}

pub(crate) fn validate_install_target(
    target: InstallTarget<'_>,
    extras: &ExtrasSpecification,
    groups: &DependencyGroupsWithDefaults,
) -> Result<()> {
    target.validate_extras(extras)?;
    target.validate_groups(groups)?;
    detect_conflicts(&target, extras, groups)?;
    Ok(())
}

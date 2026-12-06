use std::path::PathBuf;

use crate::{
    DownloadArgs, Maybe, ProjectDependencyGroupsArgs,
    options::{flag, resolve_flag_pair},
};
use uv_cache::Refresh;
use uv_configuration::{
    DependencyGroups, DevMode, ExtrasSpecification, PlatformOs, TargetTriple, parse_glibc,
    parse_machine, validate_python_platform,
};
use uv_normalize::PackageName;
use uv_platform_tags::Arch;
use uv_python_types::ImplementationName;
use uv_settings::{EnvironmentOptions, FilesystemOptions, PythonInstallMirrors};

use super::{
    FrozenFlag, FrozenSource, LockCheck, LockedFlag, ResolverSettings, resolve_frozen,
    resolve_lock_check, resolve_lock_flags, resolve_resolver_settings,
};

/// The resolved settings to use for a `download` invocation.
#[derive(Debug, Clone)]
pub struct DownloadSettings {
    pub lock_check: LockCheck,
    pub frozen: Option<FrozenSource>,
    pub extras: ExtrasSpecification,
    pub groups: DependencyGroups,
    pub output_dir: PathBuf,
    pub python_platform: Option<TargetTriple>,
    pub platform: Option<PlatformOs>,
    pub machine: Option<Arch>,
    pub glibc: Option<(u16, u16)>,
    pub implementation: Option<ImplementationName>,
    pub all_packages: bool,
    pub package: Vec<PackageName>,
    pub python: Option<String>,
    pub install_mirrors: PythonInstallMirrors,
    pub settings: ResolverSettings,
    pub refresh: Refresh,
}

impl DownloadSettings {
    /// Resolve the [`DownloadSettings`] from the CLI and filesystem configuration.
    pub fn resolve(
        args: DownloadArgs,
        filesystem: Option<FilesystemOptions>,
        environment: EnvironmentOptions,
    ) -> anyhow::Result<Self> {
        let DownloadArgs {
            extra,
            all_extras,
            no_extra,
            no_all_extras,
            dependency_groups:
                ProjectDependencyGroupsArgs {
                    dev,
                    no_dev,
                    only_dev,
                    group,
                    no_group,
                    no_default_groups,
                    only_group,
                    all_groups,
                },
            locked,
            frozen,
            resolver,
            build,
            refresh,
            python,
            python_platform,
            platform,
            machine,
            glibc,
            implementation,
            all_packages,
            package,
            output_dir,
        } = args;

        // An explicit target supersedes the convenience flags, including their value validation.
        let (platform, machine, glibc) = if python_platform.is_some() {
            (None, None, None)
        } else {
            (
                platform
                    .as_deref()
                    .map(str::parse)
                    .transpose()
                    .map_err(|error| anyhow::anyhow!("invalid --platform: {error}"))?,
                machine
                    .as_deref()
                    .map(parse_machine)
                    .transpose()
                    .map_err(|error| anyhow::anyhow!("invalid --machine: {error}"))?,
                glibc
                    .as_deref()
                    .map(parse_glibc)
                    .transpose()
                    .map_err(|error| anyhow::anyhow!("invalid --glibc: {error}"))?,
            )
        };

        let python_platform = validate_python_platform(python_platform, platform, machine, glibc)
            .map_err(anyhow::Error::msg)?;

        let filesystem_install_mirrors = filesystem
            .clone()
            .map(|fs| fs.install_mirrors.clone())
            .unwrap_or_default();

        let settings = resolve_resolver_settings(resolver, build, filesystem, &environment)?;

        let (dev, no_dev) = resolve_flag_pair(
            dev,
            no_dev,
            "dev",
            "no-dev",
            Some(environment.dev),
            Some(environment.no_dev),
        );

        // Resolve flags from CLI and environment variables.
        let locked = resolve_lock_check(locked, false, LockedFlag::Locked, environment.locked);
        let frozen = resolve_frozen(frozen, false, FrozenFlag::Frozen, environment.frozen);
        let (locked, frozen) = resolve_lock_flags(locked, frozen)?;

        Ok(Self {
            lock_check: locked,
            frozen,
            extras: ExtrasSpecification::from_args(
                extra.unwrap_or_default(),
                no_extra,
                false,
                vec![],
                flag(all_extras, no_all_extras, "all-extras")?.unwrap_or_default(),
            ),
            groups: DependencyGroups::from_args(
                DevMode::from_args(dev.into(), no_dev.into(), only_dev),
                group,
                if no_group.is_empty() {
                    environment.no_group.clone().unwrap_or_default()
                } else {
                    no_group
                },
                no_default_groups,
                only_group,
                all_groups,
            ),
            output_dir,
            python_platform,
            platform,
            machine,
            all_packages,
            package,
            glibc,
            implementation,
            python: python.and_then(Maybe::into_option),
            refresh: Refresh::try_from(refresh)?,
            settings,
            install_mirrors: environment
                .install_mirrors
                .combine(filesystem_install_mirrors),
        })
    }
}

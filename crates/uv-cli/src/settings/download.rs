use std::fmt;

use uv_cache::Refresh;
use uv_configuration::{ExtrasSpecification, PlatformSpec};
use uv_settings::{DownloadOptions, EnvironmentOptions, FilesystemOptions};

use super::{
    FrozenFlag, LockedFlag, resolve_dependency_groups, resolve_frozen, resolve_lock_check,
    resolve_lock_flags, resolve_resolver_settings,
};
use crate::{DownloadArgs, Maybe, options::flag};

/// The resolved settings to use for a `download` invocation.
#[derive(Clone)]
pub struct DownloadSettings {
    pub options: DownloadOptions,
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
            dependency_groups,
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

        let platform = PlatformSpec::from_args(
            python_platform,
            platform.as_deref(),
            machine.as_deref(),
            glibc.as_deref(),
        )
        .map_err(anyhow::Error::msg)?;

        let filesystem_install_mirrors = filesystem
            .as_ref()
            .map_or_default(|fs| fs.install_mirrors.clone());
        let resolver = resolve_resolver_settings(resolver, build, filesystem, &environment)?;

        // Resolve flags from CLI and environment variables.
        let locked = resolve_lock_check(locked, false, LockedFlag::Locked, environment.locked);
        let frozen = resolve_frozen(frozen, false, FrozenFlag::Frozen, environment.frozen);
        let (locked, frozen) = resolve_lock_flags(locked, frozen)?;

        let options = DownloadOptions {
            lock_check: locked,
            frozen,
            extras: ExtrasSpecification::from_args(
                extra.unwrap_or_default(),
                no_extra,
                false,
                vec![],
                flag(all_extras, no_all_extras, "all-extras")?.unwrap_or_default(),
            ),
            groups: resolve_dependency_groups(dependency_groups, &environment),
            output_dir,
            platform,
            all_packages,
            package,
            implementation,
            python: python.and_then(Maybe::into_option),
            resolver,
            install_mirrors: environment
                .install_mirrors
                .combine(filesystem_install_mirrors),
        };
        Ok(Self {
            options,
            refresh: Refresh::try_from(refresh)?,
        })
    }
}

// Keep the individual platform flags visible in the flat `--show-settings` output.
impl fmt::Debug for DownloadSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let options = &self.options;
        f.debug_struct("DownloadSettings")
            .field("lock_check", &options.lock_check)
            .field("frozen", &options.frozen)
            .field("extras", &options.extras)
            .field("groups", &options.groups)
            .field("output_dir", &options.output_dir)
            .field("python_platform", &options.platform.python_platform)
            .field("platform", &options.platform.platform)
            .field("machine", &options.platform.machine)
            .field("glibc", &options.platform.glibc)
            .field("implementation", &options.implementation)
            .field("all_packages", &options.all_packages)
            .field("package", &options.package)
            .field("python", &options.python)
            .field("install_mirrors", &options.install_mirrors)
            .field("settings", &options.resolver)
            .field("refresh", &self.refresh)
            .finish()
    }
}

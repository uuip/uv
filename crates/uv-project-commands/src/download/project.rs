use anyhow::{Result, bail};

use uv_client::{RegistryClient, RegistryClientBuilder};
use uv_command_support::UvError;
use uv_configuration::{
    ActiveEnvironment, DependencyGroupsWithDefaults, ExtrasSpecification,
    ExtrasSpecificationWithDefaults, InstallOptions, TargetTriple,
};
use uv_dispatch::UniversalState;
use uv_distribution_types::{RequiresPython, Resolution};
use uv_environment_operations::install_target::{InstallTarget, PackageSelection};
use uv_environment_operations::{
    ProjectEnvironmentPolicy, ProjectEnvironmentTarget, ProjectInterpreter,
    store_credentials_from_target,
};
use uv_lock::{Installable, Lock};
use uv_lock_operations::{
    DiscoveredProject, LockMode, LockOperation, LockTarget, validate_locked_packages,
};
use uv_normalize::{DefaultExtras, PackageName};
use uv_python_discovery::{ProjectPythonRequest, PythonRequestSource};
use uv_python_interpreter::Interpreter;
use uv_python_types::{ImplementationName, PythonDownloadRequest, PythonRequest, VersionRequest};
use uv_resolve_operations::loggers::DefaultResolveLogger;
use uv_resolve_operations::{resolution_markers, resolution_tags};
use uv_settings::LockCheck;
use uv_workspace::Workspace;

use super::Download;
use crate::selection::{
    discover_project, locked_default_groups, selected_project, validate_install_target,
};

impl Download<'_> {
    pub(super) async fn resolve_project(
        &self,
    ) -> Result<(Resolution, RegistryClient, Option<PackageName>)> {
        let options = &self.options;
        let source = discover_project(
            self.project_dir,
            &options.package,
            options.frozen,
            self.preview,
            self.cache,
            self.workspace_cache,
        )
        .await?;
        let project_name = match &source {
            DiscoveredProject::Manifest(project) => {
                if options.frozen.is_none() {
                    for name in &options.package {
                        if !project.workspace().packages().contains_key(name) {
                            bail!("Package {name} not found in workspace");
                        }
                    }
                }
                project.project_name()
            }
            DiscoveredProject::Lockfile(workspace) => workspace.current_project(self.project_dir),
        };
        let selected = selected_project(&options.package, project_name);
        let selection =
            PackageSelection::from_args(options.all_packages, &options.package, project_name);

        // Frozen member defaults and group requirements can affect interpreter selection.
        let frozen_lock = if let DiscoveredProject::Manifest(project) = &source
            && let Some(frozen) = options.frozen
        {
            let lock = LockTarget::from(project.workspace())
                .read_frozen(frozen.into())
                .await
                .map_err(UvError::from)?;
            validate_locked_packages(&lock, &options.package)?;
            Some(lock)
        } else {
            None
        };
        let groups = match &source {
            DiscoveredProject::Manifest(project) => options.groups.with_defaults(
                match locked_default_groups(frozen_lock.as_ref(), &options.package) {
                    Some(defaults) => defaults,
                    None => project.default_groups()?,
                },
            ),
            DiscoveredProject::Lockfile(workspace) => {
                workspace.resolve_groups(&options.groups, selected)?
            }
        };
        let extras = options.extras.with_defaults(DefaultExtras::default());
        let interpreter = self
            .discover_interpreter(
                &source,
                project_name,
                selection,
                frozen_lock.as_ref(),
                &extras,
                &groups,
            )
            .await?;
        let platform = options
            .platform
            .resolve(interpreter.platform())
            .map_err(anyhow::Error::msg)?;

        let resolved_lock;
        let lock = match &source {
            DiscoveredProject::Lockfile(workspace) => workspace.lock(),
            DiscoveredProject::Manifest(project) => {
                resolved_lock = match frozen_lock {
                    Some(lock) => lock,
                    None => self.lock_project(project.workspace(), &interpreter).await?,
                };
                &resolved_lock
            }
        };

        let target = make_install_target(&source, project_name, lock, selection);
        let resolution =
            self.resolve_artifacts(target, &interpreter, platform.as_ref(), &extras, &groups)?;

        // The lock omits credentials. Load them from the target before making artifact requests.
        let builder = self
            .client_builder
            .clone()
            .keyring(options.resolver.keyring_provider);
        store_credentials_from_target(target, &builder)?;
        let client = RegistryClientBuilder::new(builder, self.cache.clone())
            .index_locations(options.resolver.index_locations.clone())
            .index_strategy(options.resolver.index_strategy)
            .markers(interpreter.markers())
            .platform(interpreter.platform())
            .build()?;
        Ok((resolution, client, selected.cloned()))
    }

    async fn discover_interpreter(
        &self,
        source: &DiscoveredProject,
        project_name: Option<&PackageName>,
        selection: PackageSelection<'_>,
        frozen_lock: Option<&Lock>,
        extras: &ExtrasSpecification,
        groups: &DependencyGroupsWithDefaults,
    ) -> Result<Interpreter> {
        let request = self.options.python.as_deref().map(PythonRequest::parse);
        let (environment, mut python) = match source {
            DiscoveredProject::Manifest(project) => {
                let workspace = project.workspace();
                let python = if let Some(lock) = frozen_lock
                    && lock.member_group_metadata().is_some()
                {
                    let target = InstallTarget::from_project(project, lock, selection);
                    ProjectPythonRequest::from_requirements(
                        request,
                        Some(workspace.install_path().as_path()),
                        Some(target.python_requirement(groups)?),
                        self.project_dir,
                        self.config_discovery,
                    )
                    .await?
                } else {
                    let mut python = ProjectPythonRequest::from_request(
                        request,
                        Some(workspace),
                        groups,
                        self.project_dir,
                        self.config_discovery,
                    )
                    .await?;
                    // Older locks lack group metadata. Narrow automatic discovery by the lock
                    // as well as the manifest, without overriding an explicit request or pin.
                    if let Some(lock) = frozen_lock
                        && let PythonRequestSource::RequiresPython = python.source()
                    {
                        let locked = lock.requires_python();
                        let requires_python = if let Some(manifest) = python.requires_python() {
                            let Some(intersection) = RequiresPython::intersection(
                                [locked.specifiers(), manifest.specifiers()].into_iter(),
                            ) else {
                                bail!(
                                    "The lockfile's Python requirement `{locked}` is incompatible \
                                     with the project's Python requirement `{manifest}`"
                                );
                            };
                            intersection
                        } else {
                            locked.clone()
                        };
                        python.python_request =
                            PythonRequest::from_specifiers(requires_python.specifiers());
                    }
                    python
                };
                (ProjectEnvironmentTarget::from(workspace), python)
            }
            DiscoveredProject::Lockfile(workspace) => {
                let target = make_install_target(source, project_name, workspace.lock(), selection);
                // A lockfile-only selection can be validated before looking for Python.
                validate_install_target(target, extras, groups)?;
                let python = ProjectPythonRequest::from_requirements(
                    request,
                    Some(workspace.root()),
                    Some(target.python_requirement(groups)?),
                    self.project_dir,
                    self.config_discovery,
                )
                .await?;
                (
                    ProjectEnvironmentTarget::Lockfile {
                        root: workspace.root(),
                        lock: workspace.lock(),
                    },
                    python,
                )
            }
        };
        python.python_request = with_implementation(
            python.python_request.take(),
            self.options.implementation,
            self.options.python.is_some(),
        )?;
        let interpreter = ProjectInterpreter::discover(
            environment,
            python,
            &self.client_builder,
            self.python_preference,
            self.python_arch,
            self.python_downloads,
            &self.options.install_mirrors,
            ProjectEnvironmentPolicy::Optional,
            ActiveEnvironment::Ignore,
            self.cache,
            self.printer,
        )
        .await?
        .into_interpreter();
        if let Some(implementation) = self.options.implementation
            && !interpreter.matches_implementation(implementation)
        {
            bail!("The selected interpreter does not match --implementation {implementation}");
        }
        Ok(interpreter)
    }

    async fn lock_project(&self, workspace: &Workspace, interpreter: &Interpreter) -> Result<Lock> {
        let state = UniversalState::default();
        let mode = match self.options.lock_check {
            LockCheck::Enabled(source) => LockMode::Locked(interpreter, source),
            LockCheck::Disabled => LockMode::Write(interpreter),
        };
        let result = Box::pin(
            LockOperation::new(
                mode,
                &self.options.resolver,
                &self.client_builder,
                &state,
                Box::new(DefaultResolveLogger),
                &self.concurrency,
                self.cache,
                self.workspace_cache,
                self.printer,
                self.preview,
            )
            .with_preview_downgrade(self.allow_preview_downgrade)
            .execute(LockTarget::from(workspace)),
        )
        .await
        .map_err(UvError::from)?;
        Ok(result.into_lock())
    }

    fn resolve_artifacts(
        &self,
        target: InstallTarget<'_>,
        interpreter: &Interpreter,
        platform: Option<&TargetTriple>,
        extras: &ExtrasSpecificationWithDefaults,
        groups: &DependencyGroupsWithDefaults,
    ) -> Result<Resolution> {
        let lock = target.lock();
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

        let marker_env = resolution_markers(None, platform, interpreter);
        let tags = resolution_tags(None, platform, interpreter)?;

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

        if !matches!(target, InstallTarget::Lockfile { .. }) {
            validate_install_target(target, extras, groups)?;
        }
        Ok(target.to_resolution(
            &marker_env,
            &tags,
            extras,
            groups,
            &self.options.resolver.build_options,
            &InstallOptions::for_download(),
        )?)
    }
}

/// Select dependencies using the shared workspace package selection rules.
fn make_install_target<'a>(
    source: &'a DiscoveredProject,
    project_name: Option<&'a PackageName>,
    lock: &'a Lock,
    selection: PackageSelection<'a>,
) -> InstallTarget<'a> {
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

#[cfg(test)]
mod tests {
    use super::with_implementation;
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
}

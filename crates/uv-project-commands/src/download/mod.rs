//! Resolve project dependencies and write their archives without installing them.

mod artifact;
mod materialize;
mod project;
mod reporter;

use std::fmt::Write;
use std::path::Path;

use anyhow::Result;
use owo_colors::OwoColorize;

use uv_cache::Cache;
use uv_client::BaseClientBuilder;
use uv_command_support::{ExitStatus, Printer};
use uv_configuration::Concurrency;
use uv_lock_operations::LockfileDowngrade;
use uv_preview::Preview;
use uv_python_discovery::ConfigDiscovery;
use uv_python_types::{PythonArchitecture, PythonDownloads, PythonPreference};
use uv_settings::DownloadOptions;
use uv_workspace::WorkspaceCache;

use self::artifact::prepare_artifacts;
use self::materialize::materialize_artifacts;

/// A project download and the resources used to resolve its dependencies.
pub struct Download<'a> {
    pub project_dir: &'a Path,
    pub options: DownloadOptions,
    pub lockfile_downgrade: LockfileDowngrade,
    pub python_preference: PythonPreference,
    pub python_arch: Option<PythonArchitecture>,
    pub python_downloads: PythonDownloads,
    pub client_builder: BaseClientBuilder<'a>,
    pub concurrency: Concurrency,
    pub config_discovery: ConfigDiscovery,
    pub cache: &'a Cache,
    pub workspace_cache: &'a WorkspaceCache,
    pub printer: Printer,
    pub preview: Preview,
}

impl Download<'_> {
    pub async fn run(self) -> Result<ExitStatus> {
        let (resolution, client, selected_project) = self.resolve_project().await?;
        let artifacts = prepare_artifacts(
            &resolution,
            &self.options.output_dir,
            selected_project.as_ref(),
        )?;
        let report = materialize_artifacts(
            artifacts,
            client,
            self.concurrency.downloads_semaphore,
            self.printer,
        )
        .await?;

        writeln!(
            self.printer.stderr(),
            "Downloaded {} artifact{} ({} already existed) to {}",
            report.written,
            if report.written == 1 { "" } else { "s" },
            report.already_existed,
            self.options.output_dir.display().cyan(),
        )?;

        Ok(ExitStatus::Success)
    }
}

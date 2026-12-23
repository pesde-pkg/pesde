use std::num::NonZero;
use std::sync::Arc;

use anyhow::Context as _;
use clap::Subcommand;
use pesde::Project;
use pesde::WorkspaceMember;

use crate::cli::impls::source::CliSourceProvider;
use crate::cli::impls::source::Registries;
use crate::cli::impls::store::FsStore;
use crate::cli::impls::vfs::FsVfs;
use crate::cli::scripts::CliHookRunner;

mod add;
mod auth;
mod cas;
mod convert;
mod execute;
mod init;
mod install;
mod list;
mod outdated;
mod registry;
mod remove;
mod run;
mod update;

#[derive(Debug, Subcommand)]
pub enum Command {
	#[command(subcommand)]
	Auth(auth::AuthCommand),

	#[command(subcommand)]
	Cas(cas::CasCommand),

	Registry(registry::RegistryCommand),

	Init(init::InitCommand),

	Add(add::AddCommand),

	Remove(remove::RemoveCommand),

	List(list::ListCommand),

	Install(install::InstallCommand),

	Outdated(outdated::OutdatedCommand),

	Update(update::UpdateCommand),

	Run(run::RunCommand),

	Execute(execute::ExecuteCommand),

	Convert(convert::ConvertCommand),
}

impl Command {
	pub async fn run(self, ctx: CommandContext) -> anyhow::Result<()> {
		match self {
			Command::Auth(cmd) => cmd.run().await,
			Command::Cas(cmd) => cmd.run(ctx).await,
			Command::Registry(cmd) => cmd.run(ctx).await,
			Command::Init(cmd) => cmd.run(ctx).await,
			Command::Add(cmd) => cmd.run(ctx).await,
			Command::Remove(cmd) => cmd.run(ctx).await,
			Command::List(cmd) => cmd.run(ctx).await,
			Command::Install(cmd) => cmd.run(ctx).await,
			Command::Outdated(cmd) => cmd.run(ctx).await,
			Command::Update(cmd) => cmd.run(ctx).await,
			Command::Run(cmd) => cmd.run(ctx).await,
			Command::Execute(cmd) => cmd.run(ctx).await,
			Command::Convert(cmd) => cmd.run(),
		}
	}
}

#[derive(Debug)]
pub struct CommandContext {
	reqwest: std::sync::LazyLock<(reqwest::Client, reqwest::Client)>,
	cwd: std::sync::LazyLock<std::path::PathBuf>,
	registries: tokio::sync::OnceCell<Registries>,
	project: tokio::sync::OnceCell<(Arc<FsVfs>, Arc<FsStore>, Project, WorkspaceMember)>,
	cli_config: tokio::sync::OnceCell<crate::cli::config::CliConfig>,
	network_concurrency: NonZero<usize>,
}

impl CommandContext {
	pub fn new(network_concurrency: NonZero<usize>) -> Self {
		Self {
			reqwest: std::sync::LazyLock::new(|| {
				let builder = || {
					reqwest::Client::builder().user_agent(concat!(
						env!("CARGO_PKG_NAME"),
						"/",
						env!("CARGO_PKG_VERSION")
					))
				};

				let reqwest = builder().build().expect("failed to build reqwest client");

				let reqwest_no_decompression = builder()
					.no_gzip()
					.no_brotli()
					.no_deflate()
					.no_zstd()
					.build()
					.expect("failed to build reqwest client with no decompression");

				(reqwest, reqwest_no_decompression)
			}),
			cwd: std::sync::LazyLock::new(|| {
				std::env::current_dir().expect("failed to get current working directory")
			}),
			registries: tokio::sync::OnceCell::new(),
			project: tokio::sync::OnceCell::new(),
			cli_config: tokio::sync::OnceCell::new(),
			network_concurrency,
		}
	}
}

mod impls {
	use crate::cli::config::read_config;

	use super::*;

	impl CommandContext {
		pub async fn vfs(&self) -> anyhow::Result<&Arc<FsVfs>> {
			Ok(&self.init_project().await?.0)
		}

		pub async fn store(&self) -> anyhow::Result<&Arc<FsStore>> {
			Ok(&self.init_project().await?.1)
		}

		pub async fn project(&self) -> anyhow::Result<&Project> {
			Ok(&self.init_project().await?.2)
		}

		pub async fn member(&self) -> anyhow::Result<&WorkspaceMember> {
			Ok(&self.init_project().await?.3)
		}

		pub async fn execute_script<H: crate::cli::scripts::ExecuteScriptHooks>(
			&self,
			script: &str,
			hooks: &mut H,
			args: Vec<std::ffi::OsString>,
		) -> anyhow::Result<i32> {
			crate::cli::scripts::execute_script(self.cwd.clone(), script, hooks, args).await
		}

		pub async fn cli_config(&self) -> anyhow::Result<&crate::cli::config::CliConfig> {
			self.cli_config
				.get_or_try_init(|| async { read_config().await })
				.await
		}

		pub async fn registries(&self) -> anyhow::Result<Registries> {
			self.registries
				.get_or_try_init(|| async {
					let cli_config = self.cli_config().await?;
					Ok(Registries::new(
						self.reqwest.0.clone(),
						self.reqwest.1.clone(),
						self.network_concurrency,
						cli_config.auth_scripts.clone(),
						self.cwd.clone().into(),
					))
				})
				.await
				.cloned()
		}

		async fn init_project(
			&self,
		) -> anyhow::Result<&(Arc<FsVfs>, Arc<FsStore>, Project, WorkspaceMember)> {
			self.project
				.get_or_try_init(|| async {
					let (vfs, importer) = FsVfs::in_project(self.cwd.clone())
						.await
						.context("failed to find project roots")?;

					tracing::debug!(
						"project root: `{}`, importer: `{importer}`, cas root: `{}`",
						vfs.project_dir.display(),
						vfs.cas_dir.display()
					);

					let registries = self.registries().await?;

					let vfs = Arc::new(vfs);
					let store = Arc::new(FsStore::new(vfs.clone()));

					let project = pesde::Project::new(
						vfs.clone(),
						|workspace| {
							Arc::from(CliSourceProvider::new(
								workspace.clone(),
								registries,
								store.clone(),
							))
						},
						Arc::new(CliHookRunner::new(vfs.project_dir.clone())),
					);

					let member = project.member(importer);
					Ok((vfs, store, project, member))
				})
				.await
		}
	}
}

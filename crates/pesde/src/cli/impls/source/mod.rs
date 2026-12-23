use std::collections::HashMap;
use std::num::NonZero;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use pesde::Url;
use pesde::Workspace;
use pesde::hash::Hash;
use pesde::source::PackageId;
use pesde::source::PackageSource;
use pesde::source::SourceError;
use pesde::source::SourceId;
use pesde::source::SourceProvider;
use pesde::source::WorkspacePackageSource;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;

use crate::cli::impls::store::FsStore;
use crate::cli::registry::RegistryClient;
use crate::cli::scripts::execute_script_with_output;

mod git_index;
mod gix_git;
pub(super) mod index_legacy_pesde;
pub(super) mod index_wally;
mod registry_pesde;

pub struct CliSourceProvider {
	sources: Mutex<HashMap<SourceId, Arc<OnceCell<Arc<dyn PackageSource>>>>>,
	workspace: Workspace,
	registries: Registries,
	store: Arc<FsStore>,
}

impl CliSourceProvider {
	pub fn new(workspace: Workspace, registries: Registries, store: Arc<FsStore>) -> Self {
		Self {
			sources: Default::default(),
			workspace,
			registries,
			store,
		}
	}
}

#[async_trait]
impl SourceProvider for CliSourceProvider {
	async fn get(&self, source_id: &SourceId) -> Result<Arc<dyn PackageSource>, SourceError> {
		let cell = {
			self.sources
				.lock()
				.unwrap()
				.entry(source_id.clone())
				.or_default()
				.clone()
		};

		let source = cell
			.get_or_try_init(async || {
				tracing::debug!("initializing source `{source_id:?}`");

				anyhow::Ok(match source_id {
					SourceId::Pesde(url) => {
						let source = registry_pesde::RegistryPesdePackageSource::new(
							self.registries.client(url.clone()).await?,
							self.store.clone(),
						);

						Arc::new(source) as Arc<dyn PackageSource>
					}
					SourceId::Wally(url) => {
						let source = index_wally::IndexWallyPackageSource::new(
							url.clone(),
							self.registries.network_access(url).await?,
							self.store.clone(),
						)
						.await?;

						Arc::new(source)
					}
					SourceId::LegacyPesde(url) => {
						let source = index_legacy_pesde::IndexLegacyPesdePackageSource::new(
							url.clone(),
							self.registries.network_access(url).await?,
							self.store.clone(),
						)
						.await?;

						Arc::new(source)
					}
					SourceId::Git(url) => {
						let _permit = self.registries.network_concurrency.acquire().await?;
						let source =
							gix_git::GixGitPackageSource::new(url.clone(), self.store.clone())
								.await?;

						Arc::new(source)
					}
					SourceId::Workspace => {
						let source = WorkspacePackageSource::new(self.workspace.clone());

						Arc::new(source)
					}
				})
			})
			.await?
			.clone();

		Ok(source)
	}
}

pub fn verify_checksum(
	package_id: &PackageId,
	expected: Option<Hash>,
	actual: Hash,
) -> anyhow::Result<()> {
	if let Some(expected) = expected {
		anyhow::ensure!(
			actual == expected,
			"checksum mismatch for package `{package_id}`: expected `{expected}`, got `{actual}`",
		);
	}

	Ok(())
}

pub fn checksum_archive(
	package_id: &PackageId,
	expected: Option<Hash>,
	archive: &[u8],
) -> anyhow::Result<Hash> {
	let algorithm = expected.as_ref().map_or_default(Hash::algorithm);
	let actual = Hash::digest(algorithm, archive);
	verify_checksum(package_id, expected, actual)?;
	Ok(actual)
}

#[derive(Debug)]
struct NetworkAccess {
	pub reqwest: reqwest::Client,
	// can't be enabled per-request [https://github.com/seanmonstar/reqwest/pull/2667]
	pub reqwest_no_decompression: reqwest::Client,
	pub network_concurrency: Arc<Semaphore>,
	pub authorization: Option<Box<[u8]>>,
}

#[derive(Debug, Clone)]
pub struct Registries {
	clients: Arc<Mutex<HashMap<Url, Arc<OnceCell<Arc<RegistryClient>>>>>>,
	reqwest: reqwest::Client,
	reqwest_no_decompression: reqwest::Client,
	network_concurrency: Arc<Semaphore>,
	auth_scripts: Arc<HashMap<Url, Box<str>>>,
	auth_cwd: Box<Path>,
}
impl Registries {
	pub fn new(
		reqwest: reqwest::Client,
		reqwest_no_decompression: reqwest::Client,
		network_concurrency: NonZero<usize>,
		auth_scripts: Arc<HashMap<Url, Box<str>>>,
		auth_cwd: Box<Path>,
	) -> Self {
		Self {
			clients: Default::default(),
			reqwest,
			reqwest_no_decompression,
			network_concurrency: Arc::new(Semaphore::new(network_concurrency.get())),
			auth_scripts,
			auth_cwd,
		}
	}

	async fn network_access(&self, url: &Url) -> anyhow::Result<NetworkAccess> {
		let mut access = NetworkAccess {
			reqwest: self.reqwest.clone(),
			reqwest_no_decompression: self.reqwest_no_decompression.clone(),
			network_concurrency: self.network_concurrency.clone(),
			authorization: None,
		};

		let Some(script) = self.auth_scripts.get(url) else {
			return Ok(access);
		};

		let stdout =
			execute_script_with_output("auth script", self.auth_cwd.clone().into(), script, vec![])
				.await?;
		access.authorization = Some(stdout.into());
		Ok(access)
	}

	pub async fn client(&self, url: Url) -> anyhow::Result<Arc<RegistryClient>> {
		let cell = {
			self.clients
				.lock()
				.unwrap()
				.entry(url.clone())
				.or_default()
				.clone()
		};

		let client = cell
			.get_or_try_init(async || {
				let network_access = self.network_access(&url).await?;

				let client = RegistryClient::new(
					url,
					network_access.reqwest,
					network_access.network_concurrency,
					network_access.authorization,
				)
				.await?;

				anyhow::Ok(Arc::new(client))
			})
			.await?
			.clone();

		Ok(client)
	}
}

//! Full project setup process - downloading packages and linking them
use crate::Error;
use crate::Importer;
use crate::Project;
use crate::Resolution;
use crate::Result;

use crate::link::LinkVfs;
use crate::link::PackageLinkContext;
use crate::link::PackageStructure;
use crate::link::Shim;
use crate::patch::PatchPackageTree;
use crate::patch::load_patches;
use crate::registry::manifest::DependencyType;
use crate::reporters::DownloadProgressReporter;
use crate::reporters::DownloadsReporter;
use crate::reporters::PatchProgressReporter;
use crate::reporters::PatchesReporter;
use crate::scripts::hooks::Hook as _;
use crate::scripts::hooks::Placement;
use crate::scripts::hooks::PostInstallHook;
use crate::scripts::hooks::PostInstallInput;
use crate::scripts::hooks::PreInstallHook;
use crate::scripts::hooks::PreInstallInput;
use crate::scripts::hooks::PreInstallOutput;
use crate::scripts::hooks::PreInstallPackage;
use crate::source::PackageId;
use crate::tree::PackageTree;

use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream::FuturesUnordered;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::select;
use tokio::task::JoinSet;
use tracing::Instrument as _;
use tracing::instrument;

/// Options for which dependencies to install.
#[derive(Debug, Clone, Copy)]
pub enum InstallDependenciesMode {
	/// Install all dependencies
	All,
	/// Install all dependencies, then remove [DependencyType::Dev] dependencies
	Prod,
	/// Only install dependencies which are [DependencyType::Dev]
	Dev,
}

impl InstallDependenciesMode {
	fn fits(self, dep_ty: DependencyType) -> bool {
		match (self, dep_ty) {
			(InstallDependenciesMode::Prod, DependencyType::Dev) => false,
			(InstallDependenciesMode::Dev, dep_ty) => dep_ty == DependencyType::Dev,

			_ => true,
		}
	}
}

/// Options for installing a project.
#[derive(Debug)]
pub struct InstallOptions<Reporter = ()> {
	/// The downloads reporter.
	pub reporter: Option<Arc<Reporter>>,
	/// Which dependencies to install.
	pub install_dependencies_mode: InstallDependenciesMode,
	/// Whether to re-install all dependencies even if they are already installed
	pub force: bool,
}

impl<Reporter> Default for InstallOptions<Reporter>
where
	Reporter: DownloadsReporter + PatchesReporter + Send + Sync + 'static,
{
	fn default() -> Self {
		Self {
			reporter: None,
			install_dependencies_mode: InstallDependenciesMode::All,
			force: false,
		}
	}
}

impl<Reporter> InstallOptions<Reporter>
where
	Reporter: DownloadsReporter + PatchesReporter + Send + Sync + 'static,
{
	/// Creates a new download options.
	#[must_use]
	pub fn new() -> Self {
		Self::default()
	}

	/// Sets the downloads reporter.
	#[must_use]
	pub fn reporter(mut self, reporter: impl Into<Arc<Reporter>>) -> Self {
		self.reporter.replace(reporter.into());
		self
	}

	/// Sets which dependencies to install
	#[must_use]
	pub fn install_dependencies_mode(
		mut self,
		install_dependencies: InstallDependenciesMode,
	) -> Self {
		self.install_dependencies_mode = install_dependencies;
		self
	}

	/// Sets whether to re-install all dependencies even if they are already installed
	#[must_use]
	pub fn force(mut self, force: bool) -> Self {
		self.force = force;
		self
	}
}

impl Clone for InstallOptions {
	fn clone(&self) -> Self {
		Self {
			reporter: self.reporter.clone(),
			install_dependencies_mode: self.install_dependencies_mode,
			force: self.force,
		}
	}
}

impl Project {
	/// Installs the dependencies of the project.
	#[instrument(
		skip_all,
		fields(install_dependencies = debug(options.install_dependencies_mode)),
		level = "debug"
	)]
	pub async fn install<Reporter>(
		&self,
		resolution: &mut Resolution,
		options: InstallOptions<Reporter>,
	) -> Result<()>
	where
		Reporter: DownloadsReporter + PatchesReporter + 'static,
	{
		let InstallOptions {
			reporter,
			install_dependencies_mode,
			force,
		} = options;

		let patches = Arc::new(load_patches(self, resolution).await?);

		if force {
			tracing::debug!("force install enabled, resetting the installation state");

			let mut tasks = resolution
				.importers
				.keys()
				.map(|importer| {
					let link_vfs = LinkVfs::new(self.member(importer.clone()), Arc::default());

					async move { link_vfs.reset().await }
				})
				.collect::<FuturesUnordered<_>>();

			while tasks.try_next().await?.is_some() {}
		}

		let mut closures = HashMap::<&Importer, HashSet<PackageId>>::new();
		let mut queue = vec![];
		for (importer, graph_importer) in &resolution.importers {
			let mut closure = HashSet::new();
			queue.extend(
				graph_importer
					.dependencies
					.values()
					.filter(|(_, _, ty)| install_dependencies_mode.fits(*ty))
					.map(|(id, _, _)| id.clone()),
			);

			while let Some(pkg_id) = queue.pop() {
				if let Some(node) = resolution.graph.get(&pkg_id)
					&& closure.insert(pkg_id)
				{
					for (dep_id, dep_ty) in node.dependencies.values() {
						// don't need to download dev dependencies of dependencies
						if *dep_ty == DependencyType::Dev {
							continue;
						}
						queue.push(dep_id.clone());
					}
				}
			}

			closures.insert(importer, closure);
		}

		let placements = {
			let mut tasks = resolution
				.importers
				.iter()
				.map(|(importer, graph_importer)| {
					let closure = &closures[importer];

					let packages = closure
						.iter()
						.map(|id| {
							let node = &resolution.graph[id];

							(
								id.clone(),
								PreInstallPackage {
									aliases: graph_importer
										.dependencies
										.iter()
										.filter(|(_, (dep_id, _, ty))| {
											dep_id == id && install_dependencies_mode.fits(*ty)
										})
										.map(|(alias, _)| alias.clone())
										.collect(),
									dependencies: node
										.dependencies
										.iter()
										.filter(|(_, (_, ty))| *ty != DependencyType::Dev)
										.map(|(alias, (dep_id, _))| (alias.clone(), dep_id.clone()))
										.collect(),
									dir: match id {
										PackageId::Workspace(member) => Some(importer.diff(member)),
										_ => None,
									},
								},
							)
						})
						.collect();

					let input = PreInstallInput {
						importer: importer.clone(),
						packages,
					};

					async move {
						let output = self
							.run_hook::<PreInstallHook>(importer, &input)
							.await?
							.unwrap_or_default();

						for id in output.placements.keys() {
							if !closure.contains(id) {
								return Err(Error::hook_output(
									importer.clone(),
									PreInstallHook::NAME,
									format!("`{id}` is not installed into this member"),
								));
							}
						}

						Ok::<_, Error>((importer, output))
					}
				})
				.collect::<FuturesUnordered<_>>();

			let mut placements = HashMap::<&Importer, PreInstallOutput>::new();
			while let Some((importer, output)) = tasks.try_next().await? {
				placements.insert(importer, output);
			}

			placements
		};

		struct InstalledPackage {
			used_by: Vec<LinkVfs>,
			structure: PackageStructure,
		}

		impl InstalledPackage {
			fn is_used_by(&self, importer: &Importer) -> bool {
				self.used_by
					.iter()
					.any(|link_vfs| link_vfs.member.importer() == importer)
			}
		}

		// step 1. install packages into their subprojects
		let subprojects = resolution
			.importers
			.keys()
			.map(|importer| {
				let manual = placements[importer]
					.placements
					.iter()
					.filter(|(_, placement)| **placement == Placement::Manual)
					.map(|(id, _)| id.clone())
					.collect();

				(
					importer,
					LinkVfs::new(self.member(importer.clone()), Arc::new(manual))
						.with_patches(patches.clone()),
				)
			})
			.collect::<HashMap<_, _>>();

		let mut importer_deps = HashMap::<PackageId, Vec<LinkVfs>>::new();
		for (importer, closure) in closures {
			for id in closure {
				importer_deps
					.entry(id)
					.or_default()
					.push(subprojects[importer].clone());
			}
		}

		let mut tasks = importer_deps
			.into_iter()
			.map(|(package_id, consumers)| {
				let span = tracing::info_span!("install", package_id = package_id.to_string());

				let reporter = reporter.clone();

				let node = &resolution.graph[&package_id];
				let structure = node.structure.clone();
				let mut security = node.security.clone();

				let project = self.clone();

				let patch_set = patches.get(&package_id).cloned();

				async move {
					let source = project
						.source_provider()
						.get(&package_id.source_id())
						.await
						.map_err(Error::source)?;

					let structure = match structure {
						Some(structure) => structure,
						None => {
							source
								.inspect(&package_id, &mut security)
								.await
								.map_err(Error::source)?
								.structure
						}
					};

					let (needing_install, mut used_by) = {
						let mut tasks = consumers
							.iter()
							.map(async |link_vfs| {
								let needs = link_vfs.needs_install(&package_id).await?;
								Ok::<_, Error>((link_vfs, needs))
							})
							.collect::<FuturesUnordered<_>>();

						let mut needing_install = vec![];
						let mut used_by = vec![];
						while let Some((link_vfs, needs_install)) = tasks.try_next().await? {
							if needs_install {
								needing_install.push(link_vfs.clone());
							} else {
								used_by.push(link_vfs.clone());
							}
						}

						(needing_install, used_by)
					};

					if !needing_install.is_empty() {
						tracing::debug!("downloading");

						let progress_reporter = reporter.clone().map_or_else(
							|| Arc::new(()) as Arc<dyn DownloadProgressReporter + 'static>,
							|reporter| Arc::new(reporter.report_download(package_id.to_string())),
						);

						let tree = source
							.tree(&package_id, &mut security, progress_reporter)
							.await
							.map_err(Error::source)?;

						tracing::debug!("downloaded");

						let tree = match patch_set {
							Some(patch_set) => {
								let patch_reporter = reporter.map_or_else(
									|| Arc::new(()) as Arc<dyn PatchProgressReporter + 'static>,
									|reporter| {
										Arc::new(reporter.report_patch(package_id.to_string()))
									},
								);

								Box::new(PatchPackageTree::new(
									tree,
									project.workspace().vfs(),
									patch_set,
									patch_reporter,
								)) as Box<dyn PackageTree>
							}
							None => tree,
						};

						{
							let mut tasks = needing_install
								.iter()
								.map(|link_vfs| {
									link_vfs.install_package(&package_id, &structure, &*tree)
								})
								.collect::<FuturesUnordered<_>>();

							while tasks.try_next().await?.is_some() {}
						}

						used_by.extend(needing_install);
					}

					Ok((
						package_id,
						security,
						InstalledPackage { used_by, structure },
					))
				}
				.instrument(span)
			})
			.collect::<JoinSet<Result<_>>>();

		let mut installed_packages = HashMap::<PackageId, InstalledPackage>::new();
		while let Some(task) = tasks.join_next().await {
			let (id, security, installed) = task.unwrap()?;
			resolution.graph.get_mut(&id).unwrap().security = security;
			installed_packages.insert(id, installed);
		}

		tracing::debug!("installed all packages, proceeding to link");

		// TODO: reconsider how packagestructure works/where it originates from.

		// step 2. remove packages left over from the previous install
		let mut tasks = subprojects
			.iter()
			.map(|(importer, link_vfs)| {
				let used_packages = installed_packages
					.iter()
					.filter(|(_, installed)| installed.is_used_by(importer))
					.map(|(id, _)| id);

				link_vfs.prune_unused_packages(used_packages)
			})
			.collect::<FuturesUnordered<_>>();

		while tasks.try_next().await?.is_some() {}

		let mut package_tasks = FuturesUnordered::new();
		let mut importer_tasks = FuturesUnordered::new();

		// step 3. link packages into their subprojects' dependencies
		for (id, installed) in &installed_packages {
			for link_vfs in &installed.used_by {
				let link_context = PackageLinkContext {
					package_id: id,
					structure: &installed.structure,
				};

				let dependencies =
					resolution.graph[id]
						.dependencies
						.iter()
						.filter_map(|(alias, (dep_id, _))| {
							Some((
								alias,
								PackageLinkContext {
									package_id: dep_id,
									structure: &installed_packages.get(dep_id)?.structure,
								},
							))
						});

				package_tasks.push(async move {
					link_vfs
						.link_package_depenencies(link_context, dependencies)
						.await
						.map(|shims| (link_vfs.member.importer(), shims))
				});
			}
		}

		for (importer, graph_importer) in &resolution.importers {
			importer_tasks.push(
				subprojects[importer].link_subproject(
					graph_importer
						.dependencies
						.iter()
						.filter_map(|(alias, (id, _, _))| {
							let installed = installed_packages.get(id)?;

							Some((
								alias,
								subprojects[importer].require_path_for(id, &installed.structure)?,
							))
						}),
				),
			);
		}

		let mut shims = HashMap::<&Importer, Vec<Shim>>::new();
		loop {
			select! {
				Some(task) = package_tasks.next() => {
					let (importer, linked) = task?;
					shims.entry(importer).or_default().extend(linked);
				}
				Some(task) = importer_tasks.next() => {
					task?;
				}
				else => break,
			}
		}

		// step 4. run the post install hooks, and put their output in place
		let mut tasks = resolution
			.importers
			.iter()
			.map(|(importer, graph_importer)| {
				let link_vfs = &subprojects[importer];

				let mut packages = installed_packages
					.iter()
					.filter(|(_, installed)| installed.is_used_by(importer))
					.map(|(id, installed)| {
						(
							id.clone(),
							link_vfs.link_package(id, &installed.structure, importer),
						)
					})
					.collect::<HashMap<_, _>>();

				for (alias, (id, _, _)) in &graph_importer.dependencies {
					if let Some(package) = packages.get_mut(id) {
						package.aliases.insert(alias.clone());
					}
				}

				let shims = shims.remove(importer).unwrap_or_default();
				let input = PostInstallInput {
					importer: importer.clone(),
					dependencies_dir: link_vfs.dependencies_dir_from(importer),
					packages,
					shims: shims.iter().map(|shim| shim.for_hook(importer)).collect(),
				};

				async move {
					let written = match self.run_hook::<PostInstallHook>(importer, &input).await? {
						Some(output) => link_vfs.apply_hook_output(&shims, &output).await?,
						None => Default::default(),
					};

					link_vfs.record_hook_files(written, &shims).await
				}
			})
			.collect::<FuturesUnordered<_>>();

		while tasks.try_next().await?.is_some() {}

		Ok(())
	}
}

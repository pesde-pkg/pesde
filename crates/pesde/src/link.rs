#![expect(deprecated)]
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use crate::registry::manifest::Alias;
use crate::registry::manifest::ManifestExports;
use crate::registry::manifest::config_luau::LuauConfig;
use crate::registry::manifest::wally_compat::WallyLocalName;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;
use futures::TryFutureExt as _;
use futures::TryStreamExt as _;
use futures::future::Either;
use futures::stream::FuturesUnordered;
use serde::Deserialize;
use serde::Serialize;
use tokio::task::JoinSet;

use crate::__private::str_as_fs_safe;
use crate::Error;
use crate::Importer;
use crate::Result;
use crate::WorkspaceMember;
use crate::legacy::TargetKind;
use crate::patch::PatchSet;
use crate::scripts::hooks::Hook as _;
use crate::scripts::hooks::PostInstallHook;
use crate::scripts::hooks::PostInstallOutput;
use crate::scripts::hooks::PostInstallPackage;
use crate::scripts::hooks::PostInstallShim;
use crate::source::PackageId;
use crate::tree::Intent;
use crate::tree::PackageTree;
use crate::tree::PlaceFilter;
use crate::vfs::VfsPath;

// A light wrapper over Vfs methods that is context-specific to linking.
#[derive(Debug, Clone)]
pub(crate) struct LinkVfs {
	pub(crate) member: WorkspaceMember,
	dependencies_dir: VfsPath,
	manual: Arc<HashSet<PackageId>>,
	patches: Arc<HashMap<PackageId, Arc<PatchSet>>>,
}

impl LinkVfs {
	pub(crate) fn new(member: WorkspaceMember, manual: Arc<HashSet<PackageId>>) -> Self {
		Self {
			dependencies_dir: member
				.importer()
				.join(&"pesde/dependencies".parse().unwrap()),
			member,
			manual,
			patches: Arc::default(),
		}
	}

	pub(crate) fn with_patches(mut self, patches: Arc<HashMap<PackageId, Arc<PatchSet>>>) -> Self {
		self.patches = patches;
		self
	}

	fn packages_dir(&self) -> VfsPath {
		self.dependencies_dir.join(&".pesde".parse().unwrap())
	}

	fn package_dir_name(&self, package: &PackageId) -> VfsPath {
		let mut name = str_as_fs_safe(&package.to_string());

		if let Some(patches) = self.patches.get(package) {
			name.push_str("_patched_");
			name.push_str(&patches.hash().to_string()[..12]);
		}

		if self.manual.contains(package) {
			name.push_str("_manual");
		}

		name.parse().unwrap()
	}

	fn package_dir(&self, package: &PackageId) -> VfsPath {
		self.packages_dir().join(&self.package_dir_name(package))
	}

	pub(crate) async fn needs_install(&self, package: &PackageId) -> Result<bool> {
		if self.manual.contains(package) {
			return Ok(false);
		}

		if let PackageId::Workspace(_) = package {
			return Ok(true);
		}

		let path = self.package_dir(package);

		self.member
			.workspace()
			.vfs()
			.exists(&path)
			.await
			.map(|exists| !exists)
			.map_err(|e| Error::vfs(e, path))
	}

	pub(crate) async fn reset(&self) -> Result<()> {
		let vfs = self.member.workspace().vfs();

		let mut tasks = self
			.read_install_state()
			.await?
			.files
			.into_iter()
			.map(|file| {
				let vfs = vfs.clone();

				async move {
					match vfs.remove_file(&file).await {
						Ok(()) => Ok(()),
						Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
						Err(e) => Err(Error::vfs(e, file)),
					}
				}
			})
			.collect::<FuturesUnordered<_>>();

		while tasks.try_next().await?.is_some() {}

		let state_path = self.state_path();
		match vfs.clone().remove_file(&state_path).await {
			Ok(()) => {}
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
			Err(e) => return Err(Error::vfs(e, state_path)),
		}

		match vfs.remove_dir_all(&self.dependencies_dir).await {
			Ok(()) => Ok(()),
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
			Err(e) => Err(Error::vfs(e, self.dependencies_dir.clone())),
		}
	}

	fn state_path(&self) -> VfsPath {
		self.member
			.importer()
			.join(&"pesde/.install_state.toml".parse().unwrap())
	}

	async fn read_install_state(&self) -> Result<InstallState> {
		let path = self.state_path();

		match self.member.workspace().vfs().read_file(&path).await {
			Ok(mut file) => {
				let mut contents = String::new();
				file.read_to_string(&mut contents)
					.await
					.map_err(|e| Error::vfs(e, path.clone()))?;

				match toml::from_str(&contents) {
					Ok(state) => return Ok(state),
					Err(e) => {
						tracing::warn!("ignoring unreadable install state at `{path}`: {e}");
					}
				}
			}
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
			Err(e) => return Err(Error::vfs(e, path)),
		}

		Ok(InstallState::default())
	}

	pub(crate) async fn record_hook_files(
		&self,
		files: BTreeSet<VfsPath>,
		shims: &[Shim],
	) -> Result<()> {
		let vfs = self.member.workspace().vfs();
		let path = self.state_path();

		let protected = shims.iter().map(|shim| &shim.path).collect::<HashSet<_>>();

		let mut tasks = self
			.read_install_state()
			.await?
			.files
			.difference(&files)
			.filter(|file| !protected.contains(file))
			.map(|file| {
				let vfs = vfs.clone();
				let file = file.clone();

				async move {
					match vfs.remove_file(&file).await {
						Ok(()) => Ok(()),
						Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
						Err(e) => Err(Error::vfs(e, file)),
					}
				}
			})
			.collect::<JoinSet<_>>();

		while let Some(result) = tasks.join_next().await {
			result.unwrap()?;
		}

		if files.is_empty() {
			return match vfs.remove_file(&path).await {
				Ok(()) => Ok(()),
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
				Err(e) => Err(Error::vfs(e, path)),
			};
		}

		let contents = toml::to_string(&InstallState { files }).unwrap();

		vfs.write_file(&path, contents.as_bytes())
			.await
			.map_err(|e| Error::vfs(e, path))
	}

	fn install_directory(&self, package: &PackageId, structure: &PackageStructure) -> VfsPath {
		let mut path = self.package_dir(package);
		match structure {
			PackageStructure::Pesde { .. } => {}
			PackageStructure::Wally { name, server: _ } => path = path.join(&name.parse().unwrap()),
			PackageStructure::LegacyPesde { .. } => {}
		}
		path
	}

	fn files_dir(&self, package: &PackageId, structure: &PackageStructure) -> VfsPath {
		match package {
			PackageId::Workspace(member) if self.manual.contains(package) => (**member).clone(),
			_ => self.install_directory(package, structure),
		}
	}

	pub(crate) fn link_package(
		&self,
		package: &PackageId,
		structure: &PackageStructure,
		from: &Importer,
	) -> PostInstallPackage {
		PostInstallPackage {
			aliases: Default::default(),
			install_dir: from.diff(&self.install_directory(package, structure)),
			files_dir: from.diff(&self.files_dir(package, structure)),
			require_path: self
				.require_path_for(package, structure)
				.map_or_default(|p| from.diff(&p)),
		}
	}

	pub(crate) fn dependencies_dir_from(&self, from: &Importer) -> Box<str> {
		from.diff(&self.dependencies_dir)
	}

	pub(crate) async fn install_package(
		&self,
		package: &PackageId,
		structure: &PackageStructure,
		tree: &dyn PackageTree,
	) -> Result<()> {
		let install_dir = self.install_directory(package, structure);

		tree.place_into(&install_dir, Intent::Immutable, &structure.place_filter())
			.await
			.map_err(|e| Error::vfs(e, install_dir))
	}

	pub(crate) fn require_path_for(
		&self,
		package: &PackageId,
		structure: &PackageStructure,
	) -> Option<VfsPath> {
		let dir = self.install_directory(package, structure);
		match structure {
			PackageStructure::Pesde { exports, .. }
			| PackageStructure::LegacyPesde { exports, .. } => {
				Some(dir.join(&exports.lib()?.parse().unwrap()))
			}
			PackageStructure::Wally { .. } => Some(dir),
		}
	}

	async fn write_config_luau(
		&self,
		context: std::fmt::Arguments<'_>,
		mut config: LuauConfig,
		in_path: &VfsPath,
		dependencies: impl Iterator<Item = (&Alias, VfsPath)>,
	) -> Result<()> {
		let aliases = config.aliases_mut();

		for (alias, dependency_dir) in dependencies {
			let relative = in_path.diff(&dependency_dir);
			match aliases.entry(alias.clone()) {
				std::collections::btree_map::Entry::Occupied(entry) => {
					tracing::warn!("duplicate alias `{}` for {context}", entry.key());
				}
				std::collections::btree_map::Entry::Vacant(entry) => {
					entry.insert(luau_style_path(&relative).into());
				}
			}
		}

		let mut serializer = LuauSerializer {
			buf: b"return ".to_vec(),
			level: 0,
		};
		config
			.serialize(&mut serializer)
			.expect("LuauConfig should always serialize successfully");
		let contents = serializer.buf;

		let file_path = in_path.join(&".config.luau".parse().unwrap());

		self.member
			.workspace()
			.vfs()
			.write_file(&file_path, &contents)
			.await
			.map_err(|e| Error::vfs(e, file_path))?;

		Ok(())
	}

	pub(crate) async fn link_package_depenencies(
		&self,
		for_package: PackageLinkContext<'_>,
		dependencies: impl Iterator<Item = (&Alias, PackageLinkContext<'_>)>,
	) -> Result<Vec<Shim>> {
		let for_package_dir = self.install_directory(for_package.package_id, for_package.structure);

		let shims = match &for_package.structure {
			PackageStructure::Pesde { exports: _, config } => {
				self.write_config_luau(
					format_args!("package {}", for_package.package_id),
					config.clone(),
					&for_package_dir,
					dependencies.filter_map(|(alias, dependency)| {
						self.require_path_for(dependency.package_id, dependency.structure)
							.map(|require_path| (alias, require_path))
					}),
				)
				.await?;

				vec![]
			}
			PackageStructure::Wally { .. } => {
				let dependencies_dir = for_package_dir.pop().unwrap().0;

				let mut shims = vec![];
				shims.reserve_exact(dependencies.size_hint().0);

				let mut tasks = dependencies
					.filter_map(|(alias, dependency)| {
						let shim = Shim {
							package: for_package.package_id.clone(),
							alias: alias.clone(),
							dependency: dependency.package_id.clone(),
							path: dependencies_dir.join(&format!("{alias}.luau").parse().unwrap()),
							require_path: self
								.require_path_for(dependency.package_id, dependency.structure)?,
						};

						Some(async move { self.write_shim(&shim, "").await.map(|_| shim) })
					})
					.collect::<FuturesUnordered<_>>();

				while let Some(shim) = tasks.try_next().await? {
					shims.push(shim);
				}

				shims
			}
			PackageStructure::LegacyPesde { .. } => {
				let mut shims = vec![];
				shims.reserve_exact(dependencies.size_hint().0);

				let mut tasks = dependencies
					.filter_map(|(alias, dependency)| {
						let dependency_target = match &dependency.structure {
							PackageStructure::Pesde { .. } => {
								tracing::error!(
									"impossible: legacy pesde package depends on a pesde package"
								);
								return None;
							}
							PackageStructure::Wally { name: _, server } => {
								if *server {
									TargetKind::RobloxServer
								} else {
									TargetKind::Roblox
								}
							}
							PackageStructure::LegacyPesde { exports: _, target } => *target,
						};

						let dependencies_dir = for_package_dir
							.join(&dependency_target.packages_dir().parse().unwrap());

						let shim = Shim {
							package: for_package.package_id.clone(),
							alias: alias.clone(),
							dependency: dependency.package_id.clone(),
							path: dependencies_dir.join(&format!("{alias}.luau").parse().unwrap()),
							require_path: self
								.require_path_for(dependency.package_id, dependency.structure)?,
						};

						Some(async move { self.write_shim(&shim, "").await.map(|_| shim) })
					})
					.collect::<FuturesUnordered<_>>();

				while let Some(shim) = tasks.try_next().await? {
					shims.push(shim);
				}

				shims
			}
		};

		Ok(shims)
	}

	async fn write_shim(&self, shim: &Shim, context: &str) -> Result<()> {
		self.member
			.workspace()
			.vfs()
			.write_file(&shim.path, shim.contents(context).as_bytes())
			.await
			.map_err(|e| Error::vfs(e, shim.path.clone()))
	}

	pub(crate) async fn link_subproject(
		&self,
		dependencies: impl Iterator<Item = (&Alias, VfsPath)>,
	) -> Result<()> {
		self.write_config_luau(
			format_args!("member `{}`", self.member.importer()),
			self.member.deser_manifest().await?.config.clone(),
			self.member.importer(),
			dependencies,
		)
		.await?;

		Ok(())
	}

	pub(crate) async fn apply_hook_output(
		&self,
		shims: &[Shim],
		output: &PostInstallOutput,
	) -> Result<BTreeSet<VfsPath>> {
		let importer = self.member.importer();

		let fail =
			|reason: String| Error::hook_output(importer.clone(), PostInstallHook::NAME, reason);

		let resolve = |path: &str| -> Result<VfsPath> {
			let relative = path.strip_prefix("./").unwrap_or(path);
			if relative.is_empty() {
				return Err(fail("a path can't be empty".to_string()));
			}

			relative
				.parse()
				.map(|relative| importer.join(&relative))
				.map_err(|e| fail(format!("`{path}` is not a path inside of the member: {e}")))
		};

		let shims_by_path = shims
			.iter()
			.map(|shim| (&shim.path, shim))
			.collect::<HashMap<_, _>>();

		let mut contexts = HashMap::new();
		for (path, context) in &output.shims {
			let shim = *shims_by_path.get(&resolve(path)?).ok_or_else(|| {
				fail(format!("`{path}` is not a shim which can be given context"))
			})?;

			if contexts.insert(&shim.path, (shim, &**context)).is_some() {
				return Err(fail(format!("`{path}` is given context more than once")));
			}
		}

		let state_path = self.state_path();
		let mut files = HashMap::new();
		for (path, contents) in &output.files {
			let resolved = resolve(path)?;

			if shims_by_path.contains_key(&resolved) {
				return Err(fail(format!(
					"`{path}` is a shim, use `shims` to give it context"
				)));
			}

			if resolved == state_path {
				return Err(fail(format!("`{path}` is used by pesde")));
			}

			if files.insert(resolved, &**contents).is_some() {
				return Err(fail(format!("`{path}` is given more than once")));
			}
		}

		{
			let mut tasks = contexts
				.into_values()
				.map(|(shim, context)| Either::Left(self.write_shim(shim, context)))
				.chain(files.iter().map(|(path, contents)| {
					Either::Right(
						self.member
							.workspace()
							.vfs()
							.write_file(path, contents.as_bytes())
							.map_err(|e| Error::vfs(e, path.clone())),
					)
				}))
				.collect::<FuturesUnordered<_>>();

			while tasks.try_next().await?.is_some() {}
		}

		Ok(files.into_keys().collect())
	}

	pub(crate) async fn prune_unused_packages(
		&self,
		used_packages: impl Iterator<Item = &PackageId>,
	) -> Result<()> {
		let used_packages = used_packages
			.map(|package| self.package_dir_name(package))
			.collect::<HashSet<_>>();

		let packages_dir = self.packages_dir();

		let mut read_dir = self.member.workspace().vfs().read_dir(packages_dir.clone());

		while let Some(entry) = read_dir.next().await {
			let entry = match entry {
				Ok(e) => e,
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
				Err(e) => return Err(Error::vfs(e, packages_dir.clone())),
			};

			if !used_packages.contains(&entry.name) {
				self.member
					.workspace()
					.vfs()
					.remove_dir_all(&packages_dir.join(&entry.name))
					.await
					.map_err(|e| Error::vfs(e, entry.name))?;
			}
		}

		Ok(())
	}
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct InstallState {
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	files: BTreeSet<VfsPath>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Shim {
	pub(crate) package: PackageId,
	pub(crate) alias: Alias,
	pub(crate) dependency: PackageId,
	pub(crate) path: VfsPath,
	pub(crate) require_path: VfsPath,
}

impl Shim {
	pub(crate) fn for_hook(&self, from: &Importer) -> PostInstallShim {
		PostInstallShim {
			package: self.package.clone(),
			alias: self.alias.clone(),
			dependency: self.dependency.clone(),
			path: from.diff(&self.path),
			require_path: from.diff(&self.require_path),
		}
	}

	fn contents(&self, context: &str) -> String {
		let dir = self.path.pop().unwrap().0;
		let context = if context.is_empty() {
			format_args!("")
		} else {
			format_args!("{context}\n")
		};

		format!(
			"local module = require(\"{}\")\n{context}return module",
			luau_style_path(&dir.diff(&self.require_path)).escape_default()
		)
	}
}

fn luau_style_path(path: &str) -> &str {
	if path == "init.luau" {
		""
	} else if let Some(path) = path.strip_suffix("/init.luau") {
		path
	} else {
		path.strip_suffix(".luau").unwrap_or(path)
	}
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PackageLinkContext<'a> {
	pub package_id: &'a PackageId,
	pub structure: &'a PackageStructure,
}

/// A package's layout
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PackageStructure {
	/// Linker files in the parent of the directory containing the package's contents
	Wally {
		name: WallyLocalName,
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		server: bool,
	},
	/// Luau aliases in the directory containing the package's contents
	Pesde {
		exports: ManifestExports,
		config: LuauConfig,
	},
	/// `*_packages` directories inside the package's content directory
	LegacyPesde {
		exports: ManifestExports,
		target: crate::legacy::TargetKind,
	},
}

impl PackageStructure {
	#[must_use]
	pub const fn place_filter(&self) -> PlaceFilter {
		match self {
			Self::Wally { .. } => const { PlaceFilter::new(&[], &[]) },
			Self::Pesde { .. } => {
				const { PlaceFilter::new(&["pesde"], &[".config.luau", "default.project.json"]) }
			}
			Self::LegacyPesde { .. } => {
				const {
					PlaceFilter::new(
						const {
							&[
								TargetKind::Roblox.packages_dir(),
								TargetKind::RobloxServer.packages_dir(),
								TargetKind::Lune.packages_dir(),
								TargetKind::Luau.packages_dir(),
							]
						},
						&["default.project.json"],
					)
				}
			}
		}
	}
}

#[derive(Debug, Error)]
#[error("failed to serialize Luau config: {0}")]
struct LuauSerializeError(Box<str>);

impl<S: Into<Box<str>>> From<S> for LuauSerializeError {
	fn from(s: S) -> Self {
		Self(s.into())
	}
}

impl serde::ser::Error for LuauSerializeError {
	fn custom<T: std::fmt::Display>(msg: T) -> Self {
		Self(msg.to_string().into())
	}
}

struct LuauSerializer {
	buf: Vec<u8>,
	level: usize,
}

impl<'a> serde::Serializer for &'a mut LuauSerializer {
	type Ok = ();
	type Error = LuauSerializeError;

	type SerializeSeq = LuauCollectionSerializer<'a>;
	type SerializeTuple = serde::ser::Impossible<Self::Ok, Self::Error>;
	type SerializeTupleStruct = serde::ser::Impossible<Self::Ok, Self::Error>;
	type SerializeTupleVariant = serde::ser::Impossible<Self::Ok, Self::Error>;
	type SerializeMap = LuauCollectionSerializer<'a>;
	type SerializeStruct = LuauCollectionSerializer<'a>;
	type SerializeStructVariant = serde::ser::Impossible<Self::Ok, Self::Error>;

	fn serialize_bool(self, v: bool) -> Result<Self::Ok, Self::Error> {
		self.buf
			.extend_from_slice(if v { b"true" } else { b"false" });
		Ok(())
	}

	fn serialize_i8(self, v: i8) -> Result<Self::Ok, Self::Error> {
		self.serialize_f64(v as f64)
	}

	fn serialize_i16(self, v: i16) -> Result<Self::Ok, Self::Error> {
		self.serialize_f64(v as f64)
	}

	fn serialize_i32(self, v: i32) -> Result<Self::Ok, Self::Error> {
		self.serialize_f64(v as f64)
	}

	fn serialize_i64(self, v: i64) -> Result<Self::Ok, Self::Error> {
		const MIN: i64 = -(1 << f64::MANTISSA_DIGITS);
		const MAX: i64 = 1 << f64::MANTISSA_DIGITS;

		if !(MIN..=MAX).contains(&v) {
			return Err("i64 value is too large to serialize as a number".into());
		}
		#[expect(clippy::cast_precision_loss)]
		self.serialize_f64(v as f64)
	}

	fn serialize_u8(self, v: u8) -> Result<Self::Ok, Self::Error> {
		self.serialize_f64(v as f64)
	}

	fn serialize_u16(self, v: u16) -> Result<Self::Ok, Self::Error> {
		self.serialize_f64(v as f64)
	}

	fn serialize_u32(self, v: u32) -> Result<Self::Ok, Self::Error> {
		self.serialize_f64(v as f64)
	}

	fn serialize_u64(self, v: u64) -> Result<Self::Ok, Self::Error> {
		const MAX: u64 = 1 << f64::MANTISSA_DIGITS;
		if v > MAX {
			return Err("u64 value is too large to serialize as a number".into());
		}
		#[expect(clippy::cast_precision_loss)]
		self.serialize_f64(v as f64)
	}

	fn serialize_f32(self, v: f32) -> Result<Self::Ok, Self::Error> {
		self.serialize_f64(v as f64)
	}

	fn serialize_f64(self, v: f64) -> Result<Self::Ok, Self::Error> {
		self.buf.extend_from_slice(v.to_string().as_bytes());
		Ok(())
	}

	fn serialize_char(self, v: char) -> Result<Self::Ok, Self::Error> {
		let mut buf = [0; 4];
		let s = v.encode_utf8(&mut buf);
		self.serialize_str(s)
	}

	fn serialize_str(self, v: &str) -> Result<Self::Ok, Self::Error> {
		self.buf.push(b'"');
		let mut buf = [0; 4];
		for c in v.escape_default() {
			let s = c.encode_utf8(&mut buf);
			self.buf.extend_from_slice(s.as_bytes());
		}
		self.buf.push(b'"');
		Ok(())
	}

	fn serialize_bytes(self, _v: &[u8]) -> Result<Self::Ok, Self::Error> {
		Err("serializing bytes is not supported".into())
	}

	fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
		self.buf.extend_from_slice(b"nil");
		Ok(())
	}

	fn serialize_some<T>(self, value: &T) -> Result<Self::Ok, Self::Error>
	where
		T: ?Sized + serde::Serialize,
	{
		value.serialize(self)
	}

	fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
		Err("serializing unit is not supported".into())
	}

	fn serialize_unit_struct(self, _name: &'static str) -> Result<Self::Ok, Self::Error> {
		Err("serializing unit struct is not supported".into())
	}

	fn serialize_unit_variant(
		self,
		_name: &'static str,
		_variant_index: u32,
		_variant: &'static str,
	) -> Result<Self::Ok, Self::Error> {
		Err("serializing unit variant is not supported".into())
	}

	fn serialize_newtype_struct<T>(
		self,
		_name: &'static str,
		value: &T,
	) -> Result<Self::Ok, Self::Error>
	where
		T: ?Sized + serde::Serialize,
	{
		value.serialize(self)
	}

	fn serialize_newtype_variant<T>(
		self,
		_name: &'static str,
		_variant_index: u32,
		_variant: &'static str,
		value: &T,
	) -> Result<Self::Ok, Self::Error>
	where
		T: ?Sized + serde::Serialize,
	{
		value.serialize(self)
	}

	fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
		self.level += 1;
		self.buf.push(b'{');
		Ok(LuauCollectionSerializer {
			serializer: self,
			empty: true,
		})
	}

	fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
		Err("serializing tuple is not supported".into())
	}

	fn serialize_tuple_struct(
		self,
		_name: &'static str,
		_len: usize,
	) -> Result<Self::SerializeTupleStruct, Self::Error> {
		Err("serializing tuple struct is not supported".into())
	}

	fn serialize_tuple_variant(
		self,
		_name: &'static str,
		_variant_index: u32,
		_variant: &'static str,
		_len: usize,
	) -> Result<Self::SerializeTupleVariant, Self::Error> {
		Err("serializing tuple variant is not supported".into())
	}

	fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
		self.level += 1;
		self.buf.push(b'{');
		Ok(LuauCollectionSerializer {
			serializer: self,
			empty: true,
		})
	}

	fn serialize_struct(
		self,
		_name: &'static str,
		_len: usize,
	) -> Result<Self::SerializeStruct, Self::Error> {
		self.level += 1;
		self.buf.push(b'{');
		Ok(LuauCollectionSerializer {
			serializer: self,
			empty: true,
		})
	}

	fn serialize_struct_variant(
		self,
		_name: &'static str,
		_variant_index: u32,
		_variant: &'static str,
		_len: usize,
	) -> Result<Self::SerializeStructVariant, Self::Error> {
		Err("serializing struct variant is not supported".into())
	}
}

struct LuauCollectionSerializer<'a> {
	serializer: &'a mut LuauSerializer,
	empty: bool,
}

impl serde::ser::SerializeSeq for LuauCollectionSerializer<'_> {
	type Ok = ();
	type Error = LuauSerializeError;

	fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
	where
		T: ?Sized + serde::Serialize,
	{
		if self.empty {
			self.serializer.buf.push(b'\n');
		}
		self.empty = false;
		self.serializer
			.buf
			.extend(std::iter::repeat_n(b'\t', self.serializer.level));
		value.serialize(&mut *self.serializer)?;
		self.serializer.buf.extend_from_slice(b",\n");
		Ok(())
	}

	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.serializer.level -= 1;
		if !self.empty {
			self.serializer
				.buf
				.extend(std::iter::repeat_n(b'\t', self.serializer.level));
		}
		self.serializer.buf.push(b'}');
		Ok(())
	}
}

impl serde::ser::SerializeMap for LuauCollectionSerializer<'_> {
	type Ok = ();
	type Error = LuauSerializeError;

	fn serialize_key<T>(&mut self, key: &T) -> Result<(), Self::Error>
	where
		T: ?Sized + serde::Serialize,
	{
		if self.empty {
			self.serializer.buf.push(b'\n');
		}
		self.empty = false;
		self.serializer
			.buf
			.extend(std::iter::repeat_n(b'\t', self.serializer.level).chain(std::iter::once(b'[')));
		key.serialize(&mut *self.serializer)?;
		self.serializer.buf.extend_from_slice(b"] = ");
		Ok(())
	}

	fn serialize_value<T>(&mut self, value: &T) -> Result<(), Self::Error>
	where
		T: ?Sized + serde::Serialize,
	{
		value.serialize(&mut *self.serializer)?;
		self.serializer.buf.extend_from_slice(b",\n");
		Ok(())
	}

	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.serializer.level -= 1;
		if !self.empty {
			self.serializer
				.buf
				.extend(std::iter::repeat_n(b'\t', self.serializer.level));
		}
		self.serializer.buf.push(b'}');
		Ok(())
	}
}

impl serde::ser::SerializeStruct for LuauCollectionSerializer<'_> {
	type Ok = ();
	type Error = LuauSerializeError;

	fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
	where
		T: ?Sized + serde::Serialize,
	{
		serde::ser::SerializeMap::serialize_entry(self, key, value)
	}

	fn end(self) -> Result<Self::Ok, Self::Error> {
		serde::ser::SerializeMap::end(self)
	}
}

//! Patches.
use std::collections::HashMap;
use std::fmt::Debug;
use std::io;
use std::str::Utf8Error;
use std::sync::Arc;

use async_trait::async_trait;
use flickzeug::ApplyConfig;
use flickzeug::ApplyError;
use flickzeug::Diff;
use flickzeug::FileChangeKind;
use flickzeug::ParsePatchError;
use flickzeug::Patch;
use flickzeug::apply_bytes_with_config;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream;
use futures::stream::FuturesOrdered;
use futures::stream::FuturesUnordered;
use ouroboros::self_referencing;

use crate::Error;
use crate::Importer;
use crate::Project;
use crate::Resolution;
use crate::Result;
use crate::hash::Blake3Hash;
use crate::reporters::PatchProgressReporter;
use crate::source::PackageId;
use crate::tree::DirectoryTree;
use crate::tree::Intent;
use crate::tree::PackageTree;
use crate::tree::PlaceFilter;
use crate::vfs::Vfs;
use crate::vfs::VfsPath;

#[derive(Debug, thiserror::Error)]
#[error("patch `{patch}` failed")]
pub struct PatchError {
	pub patch: VfsPath,
	#[source]
	pub source: PatchErrorKind,
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PatchErrorKind {
	#[error("malformed patch")]
	Parse(#[from] ParsePatchError),

	#[error("non-UTF-8 file name")]
	NonUtf8FileName(#[source] Utf8Error),

	#[error("diff without file names")]
	MissingFileNames,

	#[error("`{0}` is not inside of the package")]
	UnsafePath(Box<str>),

	#[error("`{0}` does not exist")]
	MissingFile(VfsPath),

	#[error("doesn't apply to `{file}`")]
	Apply {
		file: VfsPath,
		#[source]
		source: ApplyError,
	},

	#[error(transparent)]
	Io(#[from] io::Error),
}

pub struct PatchSet {
	hash: Blake3Hash,
	inner: PatchSetInner,
}

#[self_referencing]
struct PatchSetInner {
	files: Vec<(VfsPath, Vec<u8>)>,
	#[borrows(files)]
	#[covariant]
	patches: Vec<(&'this VfsPath, Patch<'this, [u8]>)>,
}

impl Debug for PatchSet {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PatchSet")
			.field("hash", &self.hash)
			.field(
				"patches",
				&self
					.inner
					.borrow_patches()
					.iter()
					.map(|(path, _)| path)
					.collect::<Vec<_>>(),
			)
			.finish()
	}
}

impl PatchSet {
	pub(crate) async fn load(vfs: &Arc<dyn Vfs>, paths: &[VfsPath]) -> Result<Self> {
		let mut reads = paths
			.iter()
			.map(async |path| {
				let mut contents = Vec::new();
				vfs.clone()
					.read_file(path)
					.await
					.map_err(|e| Error::vfs(e, path.clone()))?
					.read_to_end(&mut contents)
					.await
					.map_err(|e| Error::vfs(e, path.clone()))?;

				Ok::<_, Error>((path.clone(), contents))
			})
			.collect::<FuturesOrdered<_>>();

		let mut files = vec![];
		files.reserve_exact(paths.len());
		let mut hasher = Blake3Hash::hasher();
		while let Some((path, contents)) = reads.try_next().await? {
			hasher.update(path.as_bytes());
			hasher.update(&(contents.len() as u64).to_le_bytes());
			hasher.update(&contents);

			files.push((path, contents));
		}

		Ok(Self {
			hash: hasher.finalize(),
			inner: PatchSetInner::try_new(files, |files| {
				files
					.iter()
					.map(|(path, contents)| {
						Patch::from_bytes(contents)
							.map(|patch| (path, patch))
							.map_err(|source| PatchError {
								patch: path.clone(),
								source: source.into(),
							})
					})
					.collect::<Result<Vec<_>, PatchError>>()
			})?,
		})
	}

	#[must_use]
	pub fn hash(&self) -> Blake3Hash {
		self.hash
	}
}

pub(crate) async fn load_patches(
	project: &Project,
	resolution: &Resolution,
) -> Result<HashMap<PackageId, Arc<PatchSet>>> {
	let root_manifest = project.member(Importer::root()).deser_manifest().await?;
	let vfs = project.workspace().vfs();

	let mut tasks = root_manifest
		.workspace
		.patches
		.iter()
		.filter(|(id, _)| {
			if matches!(id, PackageId::Workspace(_)) {
				tracing::warn!("ignoring patches for `{id}`: workspace members can't be patched");
				return false;
			}

			resolution.graph.contains_key(*id)
		})
		.map(async |(id, paths)| {
			PatchSet::load(&vfs, paths)
				.await
				.map(|set| (id.clone(), Arc::new(set)))
		})
		.collect::<FuturesUnordered<_>>();

	let mut loaded = HashMap::new();
	while let Some((id, set)) = tasks.try_next().await? {
		loaded.insert(id, set);
	}

	Ok(loaded)
}

pub struct PatchPackageTree {
	inner: Box<dyn PackageTree>,
	vfs: Arc<dyn Vfs>,
	patches: Arc<PatchSet>,
	reporter: Arc<dyn PatchProgressReporter>,
	patched: tokio::sync::OnceCell<DirectoryTree>,
}

impl PatchPackageTree {
	#[must_use]
	pub fn new(
		inner: Box<dyn PackageTree>,
		vfs: Arc<dyn Vfs>,
		patches: Arc<PatchSet>,
		reporter: Arc<dyn PatchProgressReporter>,
	) -> Self {
		Self {
			inner,
			vfs,
			patches,
			reporter,
			patched: tokio::sync::OnceCell::new(),
		}
	}
}

#[async_trait]
impl PackageTree for PatchPackageTree {
	async fn place_into(
		&self,
		at: &VfsPath,
		intent: Intent,
		filter: &PlaceFilter,
	) -> io::Result<()> {
		let patched = self
			.patched
			.get_or_try_init(|| async {
				self.inner.place_into(at, Intent::Mutable, filter).await?;

				apply_patches(&self.vfs, at, &self.patches)
					.await
					.map_err(io::Error::other)?;

				self.reporter.report_done();

				Ok::<_, io::Error>(DirectoryTree::new(self.vfs.clone(), at.clone()))
			})
			.await?;

		if patched.dir() == at {
			return Ok(());
		}

		patched.place_into(at, intent, filter).await
	}
}

async fn apply_patches(
	vfs: &Arc<dyn Vfs>,
	root: &VfsPath,
	set: &PatchSet,
) -> Result<(), PatchError> {
	let config = &ApplyConfig::default();

	stream::iter(set.inner.borrow_patches())
		.map(Ok)
		.try_for_each(|(path, patch)| async move {
			patch
				.diffs()
				.iter()
				.map(|diff| apply_diff(vfs, root, diff, config))
				.collect::<FuturesUnordered<_>>()
				.try_collect::<()>()
				.await
				.map_err(|source| PatchError {
					patch: (*path).clone(),
					source,
				})
		})
		.await
}

async fn apply_diff(
	vfs: &Arc<dyn Vfs>,
	root: &VfsPath,
	diff: &Diff<'_, [u8]>,
	config: &ApplyConfig,
) -> Result<(), PatchErrorKind> {
	let resolve = |name: &[u8]| -> Result<VfsPath, PatchErrorKind> {
		let name = std::str::from_utf8(name).map_err(PatchErrorKind::NonUtf8FileName)?;
		let name = name.strip_prefix("./").unwrap_or(name);

		match name.parse::<VfsPath>() {
			Ok(path) if !path.is_empty() => Ok(root.join(&path)),
			_ => Err(PatchErrorKind::UnsafePath(name.into())),
		}
	};

	let original = diff.original().map(resolve).transpose()?;
	let modified = diff.modified().map(resolve).transpose()?;

	let Some(target) = modified.as_ref().or(original.as_ref()) else {
		return Err(PatchErrorKind::MissingFileNames);
	};

	if let (Some(from), Some(to)) = (&original, &modified)
		&& diff.hunks().is_empty()
	{
		if from != to {
			vfs.clone().copy_file(from, to, false).await?;
			vfs.clone().remove_file(from).await?;
		}

		return Ok(());
	}

	let source = if let Some(from) = &original
		&& vfs.clone().exists(from).await?
	{
		Some(from)
	} else if vfs.clone().exists(target).await? {
		Some(target)
	} else {
		None
	};

	let mut base = Vec::new();
	match source {
		Some(source) => {
			vfs.clone()
				.read_file(source)
				.await?
				.read_to_end(&mut base)
				.await?;
		}
		None if diff.metadata().kind == FileChangeKind::Create => {}
		None => return Err(PatchErrorKind::MissingFile(target.clone())),
	}

	let (content, _) =
		apply_bytes_with_config(&base, diff, config).map_err(|source| PatchErrorKind::Apply {
			file: target.clone(),
			source,
		})?;

	if modified.is_none() && content.is_empty() {
		vfs.clone().remove_file(target).await?;
	} else {
		vfs.clone().write_file(target, &content).await?;
	}

	if let Some(from) = &original
		&& from != target
		&& source == Some(from)
	{
		vfs.clone().remove_file(from).await?;
	}

	Ok(())
}

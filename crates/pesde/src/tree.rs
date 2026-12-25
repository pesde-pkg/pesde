use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use futures::TryStreamExt as _;

use crate::MANIFEST_FILE_NAME;
use crate::Result;
use crate::vfs::Vfs;
use crate::vfs::VfsPath;
use crate::vfs::glob::VfsGlobset;
use crate::vfs::glob::VfsGlobsetVfs;

#[doc(hidden)]
pub async fn included_paths(
	vfs: impl VfsGlobsetVfs,
	root: &VfsPath,
	includes: &VfsGlobset,
) -> Result<HashSet<VfsPath>> {
	let mut paths = HashSet::from([MANIFEST_FILE_NAME.parse().unwrap()]);

	let matches = includes.matches(vfs, root);
	let mut matches = std::pin::pin!(matches);
	while let Some(path) = matches.try_next().await? {
		let relative = path.strip_prefix(&**root).unwrap_or(&path);
		let relative = relative.strip_prefix('/').unwrap_or(relative);
		paths.insert(relative.parse().unwrap());
	}

	Ok(paths)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Intent {
	Immutable,
	Mutable,
}

#[async_trait]
pub trait PackageTree: Send + Sync {
	async fn place_into(
		&self,
		at: &VfsPath,
		intent: Intent,
		filter: &PlaceFilter,
	) -> io::Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaceFilter {
	directories: &'static [&'static str],
	files: &'static [&'static str],
}

impl PlaceFilter {
	#[must_use]
	pub(crate) const fn new(
		directories: &'static [&'static str],
		files: &'static [&'static str],
	) -> Self {
		Self { directories, files }
	}

	#[must_use]
	pub fn allows(&self, path: &VfsPath, is_dir: bool) -> bool {
		let path: &str = path;

		let in_ignored_directory = self.directories.iter().any(|directory| {
			path.strip_prefix(directory)
				.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
		});
		let is_ignored_file = !is_dir && self.files.contains(&path);

		!in_ignored_directory && !is_ignored_file
	}
}

#[derive(Debug, Clone)]
pub(crate) struct DirectoryTree {
	vfs: Arc<dyn Vfs>,
	dir: VfsPath,
	included: Arc<HashSet<VfsPath>>,
}

impl DirectoryTree {
	pub(crate) fn new(vfs: Arc<dyn Vfs>, dir: VfsPath) -> Self {
		Self {
			vfs,
			dir,
			included: Default::default(),
		}
	}

	pub(crate) fn with_included(mut self, included: HashSet<VfsPath>) -> Self {
		self.included = Arc::new(included);
		self
	}

	pub(crate) fn dir(&self) -> &VfsPath {
		&self.dir
	}
}

#[async_trait]
impl PackageTree for DirectoryTree {
	async fn place_into(
		&self,
		at: &VfsPath,
		intent: Intent,
		filter: &PlaceFilter,
	) -> io::Result<()> {
		match self.vfs.clone().remove_dir_all(at).await {
			Ok(()) => {}
			Err(e) if e.kind() == io::ErrorKind::NotFound => {}
			Err(e) => return Err(e),
		}

		let mut stack = vec![VfsPath::root()];
		while let Some(relative) = stack.pop() {
			let mut read_dir = self.vfs.clone().read_dir(self.dir.join(&relative));

			while let Some(entry) = read_dir.try_next().await? {
				let path = relative.join(&entry.name);
				if !filter.allows(&path, entry.is_dir) {
					continue;
				}

				if entry.is_dir {
					stack.push(path);
					continue;
				}

				if !self.included.is_empty() && !self.included.contains(&path) {
					continue;
				}

				self.vfs
					.clone()
					.copy_file(
						&self.dir.join(&path),
						&at.join(&path),
						intent == Intent::Immutable,
					)
					.await?;
			}
		}

		Ok(())
	}
}

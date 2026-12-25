use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use async_stream::try_stream;
use async_trait::async_trait;
use futures::AsyncRead;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream::BoxStream;
use itertools::EitherOrBoth;
use itertools::Itertools as _;
use pesde::Importer;
use pesde::MANIFEST_FILE_NAME;
use pesde::vfs::DirEntry;
use pesde::vfs::Vfs;
use pesde::vfs::VfsPath;
use pesde::vfs::glob::VfsGlobset;
use pesde::vfs::glob::VfsGlobsetVfs;
use rand::RngExt as _;
use serde::Deserialize;
use thiserror::Error;
use tokio::io::AsyncReadExt as _;
use tokio_util::compat::TokioAsyncReadCompatExt as _;
use tracing::instrument;

#[derive(Debug)]
pub struct FsVfs {
	pub(crate) cas_dir: Box<Path>,
	pub(crate) project_dir: Arc<Path>,
}

impl FsVfs {
	pub async fn new(for_dir: impl Into<Arc<Path>>) -> anyhow::Result<Self> {
		let for_dir = for_dir.into();

		let cas_dir = get_linkable_dir(&for_dir)
			.await
			.with_context(|| {
				format!(
					"failed to find a linkable directory for the project directory {}",
					for_dir.display()
				)
			})?
			.join(".pesde")
			.join("cas")
			.join("v1");

		// save on having to do this everywhere
		let tmp_dir = tmp_dir_path(&cas_dir);
		tokio::fs::create_dir_all(&tmp_dir).await.with_context(|| {
			format!(
				"failed to create parent directory for CAS directory {}",
				tmp_dir.display()
			)
		})?;

		Ok(Self {
			cas_dir: cas_dir.into(),
			project_dir: for_dir,
		})
	}

	pub async fn in_project(cwd: PathBuf) -> anyhow::Result<(Self, Importer)> {
		let mut cts = cwd.components();
		let root = cts
			.by_ref()
			.take_while_inclusive(|c| !matches!(c, Component::RootDir))
			.collect::<PathBuf>();
		let cwd = cts.collect::<PathBuf>();

		let (workspace_root, importer) = find_project(&root, &cwd).await?;

		Ok((Self::new(root.join(workspace_root)).await?, importer))
	}
}

pub(crate) async fn find_project(root: &Path, cwd: &Path) -> anyhow::Result<(PathBuf, Importer)> {
	struct ProjectVfsGlobsetVfs(PathBuf);
	impl VfsGlobsetVfs for &'_ ProjectVfsGlobsetVfs {
		fn read_dir(&self, path: VfsPath) -> BoxStream<'_, std::io::Result<DirEntry>> {
			let path = self.0.join(path);
			read_dir_impl(path)
		}
	}

	let vfs = ProjectVfsGlobsetVfs(root.into());

	let mut current_path = Some(cwd.to_path_buf());
	let mut project_root = None::<PathBuf>;
	let mut workspace_dir = None::<PathBuf>;

	let mut manifest_buf = Vec::new();

	async fn get_workspace_member(
		buf: &mut Vec<u8>,
		vfs: &ProjectVfsGlobsetVfs,
		manifest_file: &mut tokio::fs::File,
		at_path: &Path,
		member_path: &Path,
	) -> anyhow::Result<bool> {
		#[derive(Deserialize, Default)]
		#[serde(default)]
		struct Workspace {
			members: VfsGlobset,
		}

		#[derive(Deserialize)]
		struct WorkspaceOnlyManifest {
			#[serde(default)]
			workspace: Workspace,
		}

		buf.clear();
		let len = manifest_file.read_to_end(buf).await?;
		let manifest: WorkspaceOnlyManifest = toml::from_slice(&buf[..len])?;

		if manifest.workspace.members.is_empty() {
			return Ok(false);
		}

		let at_path = VfsPath::from_path(at_path).context("failed to convert path to VfsPath")?;

		manifest
			.workspace
			.members
			.matches(vfs, &at_path)
			.try_any(async |p| {
				// comparing std paths by equality is fragile
				p.split('/')
					.zip_longest(member_path.components())
					.all(|elem| {
						let EitherOrBoth::Both(a, b) = elem else {
							return false;
						};

						if let Component::Normal(b) = b {
							a == b
						} else {
							false
						}
					})
			})
			.await
			.map_err(Into::into)
	}

	while let Some(path) = current_path {
		current_path = path.parent().map(Path::to_path_buf);

		if workspace_dir.is_some() && project_root.is_some() {
			break;
		}

		let manifest_path = root.join(&path).join(MANIFEST_FILE_NAME);
		let mut manifest = match tokio::fs::File::open(&manifest_path).await {
			Ok(manifest) => manifest,
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
			Err(e) => {
				return Err(e).with_context(|| {
					format!("failed to open manifest file {}", manifest_path.display())
				});
			}
		};

		match (project_root.as_ref(), workspace_dir.as_ref()) {
			(Some(project_root), None) => {
				if get_workspace_member(&mut manifest_buf, &vfs, &mut manifest, &path, project_root)
					.await?
				{
					workspace_dir = Some(path);
				}
			}

			(None, None) => {
				// initializing a new member of a workspace
				if get_workspace_member(&mut manifest_buf, &vfs, &mut manifest, &path, cwd).await? {
					workspace_dir = Some(path);
					break;
				}

				project_root = Some(path);
			}

			(_, _) => unreachable!(),
		}
	}

	// we mustn't expect the project root to be found, as that would
	// disable the ability to run pesde in a non-project directory (for example to init it)
	let project_root = project_root.unwrap_or_else(|| cwd.to_path_buf());
	let workspace_root = workspace_dir.unwrap_or_else(|| project_root.clone());

	let importer = Importer::from_path(VfsPath::from_path(
		project_root.strip_prefix(&workspace_root)?,
	)?);

	Ok((workspace_root, importer))
}

#[instrument(level = "trace")]
async fn get_linkable_dir(path: &Path) -> anyhow::Result<PathBuf> {
	let mut curr_path = PathBuf::with_capacity(path.as_os_str().len());

	let (file_in_current, temp_file_name) = {
		let mut rand = rand::rng();
		(
			path.join(format!(".pesde-linkable-dir-test-{}", rand.random::<u64>())),
			format!(".pesde-linkable-dir-test-{}", rand.random::<u64>()),
		)
	};

	tokio::fs::File::create(&file_in_current)
		.await
		.with_context(|| format!("failed to create temporary file in `{}`", path.display()))?;

	// C: and \ are different components on Windows
	#[cfg(windows)]
	let components = path.components().map(|c| {
		let mut path = c.as_os_str().to_os_string();
		if let std::path::Component::Prefix(_) = c {
			path.push(std::path::MAIN_SEPARATOR_STR);
		}

		path
	});
	#[cfg(not(windows))]
	let components = path.components().map(|c| c.as_os_str().to_os_string());

	let result = 'result: {
		for component in components {
			curr_path.push(component);

			let try_path = curr_path.join(&temp_file_name);

			if tokio::fs::hard_link(&file_in_current, &try_path)
				.await
				.is_ok()
			{
				if let Err(err) = tokio::fs::remove_file(&try_path).await {
					tracing::warn!(
						"failed to remove temporary file at `{}`: {err}",
						try_path.display()
					);
				}

				break 'result Ok(curr_path);
			}
		}

		Err(anyhow::format_err!(
			"couldn't find a linkable directory for any point in `{}`",
			curr_path.display()
		))
	};

	tokio::fs::remove_file(&file_in_current)
		.await
		.with_context(|| format!("failed to remove temporary file in `{}`", path.display()))?;

	result
}

pub(crate) fn tmp_dir_path(cas_dir: &Path) -> PathBuf {
	cas_dir.join("tmp")
}

pub(crate) fn unique_tmp_path(cas_dir: &Path) -> Box<Path> {
	tmp_dir_path(cas_dir)
		.join(format!("tmp-{}", rand::random::<u64>()))
		.into()
}

impl FsVfs {
	pub(crate) fn unique_tmp_path(&self) -> Box<Path> {
		unique_tmp_path(&self.cas_dir)
	}
}

fn read_dir_impl(path: PathBuf) -> BoxStream<'static, std::io::Result<DirEntry>> {
	try_stream!({
		let mut read_dir = match tokio::fs::read_dir(&path).await {
			Ok(dir) => dir,
			Err(e) => {
				Err(contextualize_io_error(e, &path))?;
				return;
			}
		};

		while let Some(entry) = read_dir.next_entry().await.transpose() {
			let entry = match entry {
				Ok(entry) => entry,
				Err(e) => {
					Err(contextualize_io_error(e, &path))?;
					return;
				}
			};

			yield DirEntry {
				name: entry
					.file_name()
					.into_string()
					.map_err(|name| {
						std::io::Error::new(
							std::io::ErrorKind::InvalidData,
							format!("invalid UTF-8 in file name: `{}`", name.to_string_lossy()),
						)
					})?
					.parse()
					.map_err(std::io::Error::other)?,
				is_dir: match entry.metadata().await {
					Ok(metadata) => metadata.is_dir(),
					Err(e) => {
						Err(contextualize_io_error(e, &path))?;
						return;
					}
				},
			};
		}
	})
	.boxed()
}

#[async_trait]
impl Vfs for FsVfs {
	async fn read_file(
		self: Arc<Self>,
		path: &VfsPath,
	) -> std::io::Result<Box<dyn AsyncRead + Unpin + Send>> {
		let path = self.project_dir.join(path);
		let file = tokio::fs::File::open(&path)
			.await
			.map_err(|e| contextualize_io_error(e, &path))?;
		Ok(Box::new(file.compat()))
	}

	async fn write_file(self: Arc<Self>, path: &VfsPath, contents: &[u8]) -> std::io::Result<()> {
		let temp_path = self.unique_tmp_path();
		tokio::fs::write(&temp_path, contents)
			.await
			.map_err(|e| contextualize_io_error(e, &temp_path))?;

		let path = self.project_dir.join(path);
		if let Some(parent) = path.parent() {
			tokio::fs::create_dir_all(parent)
				.await
				.map_err(|e| contextualize_io_error(e, parent))?;
		}
		tokio::fs::rename(&temp_path, &path)
			.await
			.map_err(|e| contextualize_io_error(e, &path))?;

		Ok(())
	}

	async fn copy_file(
		self: Arc<Self>,
		from: &VfsPath,
		to: &VfsPath,
		share: bool,
	) -> std::io::Result<()> {
		let from = self.project_dir.join(from);
		let to = self.project_dir.join(to);

		if let Some(parent) = to.parent() {
			tokio::fs::create_dir_all(parent)
				.await
				.map_err(|e| contextualize_io_error(e, parent))?;
		}

		if share {
			tokio::fs::hard_link(&from, &to).await
		} else {
			tokio::fs::copy(&from, &to).await.map(|_| ())
		}
		.map_err(|e| contextualize_io_error(e, &to))
	}

	async fn exists(self: Arc<Self>, path: &VfsPath) -> std::io::Result<bool> {
		let path = self.project_dir.join(path);
		tokio::fs::try_exists(&path)
			.await
			.map_err(|e| contextualize_io_error(e, &path))
	}

	fn read_dir(self: Arc<Self>, path: VfsPath) -> BoxStream<'static, std::io::Result<DirEntry>> {
		let path = self.project_dir.join(path);
		read_dir_impl(path)
	}

	async fn remove_dir_all(self: Arc<Self>, path: &VfsPath) -> std::io::Result<()> {
		let path = self.project_dir.join(path);
		tokio::fs::remove_dir_all(&path)
			.await
			.map_err(|e| contextualize_io_error(e, &path))
	}

	async fn remove_file(self: Arc<Self>, path: &VfsPath) -> std::io::Result<()> {
		let path = self.project_dir.join(path);
		tokio::fs::remove_file(&path)
			.await
			.map_err(|e| contextualize_io_error(e, &path))
	}
}

#[derive(Debug, Error)]
#[error("{1}")]
struct ContextualizeIoError<T>(#[source] std::io::Error, T);

pub(crate) fn contextualize_io_error(e: std::io::Error, path: &Path) -> std::io::Error {
	std::io::Error::new(
		e.kind(),
		ContextualizeIoError(
			e,
			anyhow::format_err!("I/O error while accessing `{}`", path.display()),
		),
	)
}

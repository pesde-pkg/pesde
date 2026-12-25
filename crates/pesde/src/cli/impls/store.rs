use std::collections::BTreeMap;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr as _;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use anyhow::Context as _;
use async_stream::try_stream;
use async_trait::async_trait;
use futures::FutureExt as _;
use futures::Stream;
use futures::StreamExt as _;
use futures::future::BoxFuture;
use pesde::DependencySecurityData;
use pesde::hash::Hash;
use pesde::hash::HashAlgorithm;
use pesde::hash::RuntimeHasher;
use pesde::reporters::DownloadProgressReporter;
use pesde::source::InspectResult;
use pesde::source::PackageId;
use pesde::source::ResolveResult;
use pesde::source::SourceError;
use pesde::tree::Intent;
use pesde::tree::PackageTree;
use pesde::tree::PlaceFilter;
use pesde::vfs::VfsPath;
use serde::Deserialize;
use serde::Serialize;
use sqlx::SqlitePool;
use sqlx::sqlite::SqlitePoolOptions;
use tokio::io::AsyncSeekExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use tokio_util::compat::Compat;
use tokio_util::compat::TokioAsyncWriteCompatExt as _;

use crate::cli::impls::source::verify_checksum;
use crate::cli::impls::vfs::FsVfs;
use crate::cli::impls::vfs::contextualize_io_error;
use crate::cli::impls::vfs::unique_tmp_path;

#[derive(Debug, Serialize, Deserialize)]
pub struct CasPackageLayoutManifest {
	#[serde(rename = "a")]
	pub hash_algorithm: HashAlgorithm,
	#[serde(rename = "e")]
	pub entries: BTreeMap<VfsPath, Option<Box<[u8]>>>,
}

#[derive(Debug)]
pub struct FsStore {
	vfs: Arc<FsVfs>,
	pool: SqlitePool,
	migrate: OnceCell<()>,
}

impl FsStore {
	pub(crate) fn cas_dir(&self) -> &Path {
		&self.vfs.cas_dir
	}

	pub fn new(vfs: Arc<FsVfs>) -> Self {
		let options = sqlx::sqlite::SqliteConnectOptions::new()
			.create_if_missing(true)
			.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
			.synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
			.filename(vfs.cas_dir.join("index.sqlite"));

		Self {
			pool: SqlitePoolOptions::new()
				.max_connections(10)
				.connect_lazy_with(options),
			migrate: OnceCell::new(),
			vfs,
		}
	}

	async fn migrate(&self) -> anyhow::Result<()> {
		self.migrate
			.get_or_try_init(|| async {
				sqlx::migrate!()
					.run(&self.pool)
					.await
					.context("failed to run SQLite migrations")?;

				anyhow::Ok(())
			})
			.await?;
		Ok(())
	}

	async fn cache_inspect(
		&self,
		package_id: &PackageId,
		inspect_result: &InspectResult,
		checksum: Option<Hash>,
	) -> anyhow::Result<()> {
		// TODO: we needn't reproducible semantics here, check if cbor-core is worth replacing
		let inspection_bytes = cbor_core::Value::serialized(inspect_result)
			.context("failed to serialize InspectResult for caching")?
			.encode();

		let row = sqlx::query!(
			r#"
INSERT INTO package_cache (id, inspection, layout, checksum)
VALUES (?1, ?2, X'', ?3)
ON CONFLICT(id) DO UPDATE SET
    inspection = iif(checksum != excluded.checksum, inspection, excluded.inspection),
    checksum = COALESCE(checksum, excluded.checksum)
RETURNING checksum AS "checksum?: sqlx::types::Text<Hash>"
            "#,
			package_id.to_string(),
			inspection_bytes,
			checksum.map(sqlx::types::Text),
		)
		.fetch_one(&self.pool)
		.await?;

		if let Some(actual) = checksum {
			verify_checksum(package_id, row.checksum.map(|c| c.0), actual)?;
		}

		Ok(())
	}

	async fn get_cached_inspect(
		&self,
		package_id: &PackageId,
	) -> anyhow::Result<(Option<InspectResult>, Option<Hash>)> {
		let row = sqlx::query!(
			r#"SELECT inspection, checksum AS "checksum?: sqlx::types::Text<Hash>" FROM package_cache WHERE id = ?1"#,
			package_id.to_string()
		)
		.fetch_optional(&self.pool)
		.await
		.context("failed to fetch cached InspectResult")?;

		let Some(row) = row else {
			return Ok((None, None));
		};

		let checksum = row.checksum.map(|c| c.0);

		let inspect_result = if row.inspection.is_empty() {
			None
		} else {
			let inspect_result = cbor_core::Value::decode_owned(row.inspection)
				.context("failed to decode InspectResult from cache")?
				.deserialized()
				.context("failed to deserialize InspectResult from cache")?;

			Some(inspect_result)
		};

		Ok((inspect_result, checksum))
	}

	pub async fn get_cached_layout(
		&self,
		package_id: &PackageId,
	) -> anyhow::Result<(Option<CasPackageLayoutManifest>, Option<Hash>)> {
		let row = sqlx::query!(
			r#"SELECT layout, checksum AS "checksum?: sqlx::types::Text<Hash>" FROM package_cache WHERE id = ?1"#,
			package_id.to_string()
		)
		.fetch_optional(&self.pool)
		.await
		.context("failed to fetch cached layout")?;

		let Some(row) = row else {
			return Ok((None, None));
		};

		let checksum = row.checksum.map(|c| c.0);

		let layout = if row.layout.is_empty() {
			None
		} else {
			let layout = cbor_core::Value::decode_owned(row.layout)
				.context("failed to decode layout from cache")?
				.deserialized()
				.context("failed to deserialize layout from cache")?;

			Some(layout)
		};

		Ok((layout, checksum))
	}

	pub async fn cache_layout(
		&self,
		package_id: &PackageId,
		layout: &CasPackageLayoutManifest,
		checksum: Option<Hash>,
	) -> anyhow::Result<()> {
		let layout_bytes = cbor_core::Value::serialized(layout)
			.context("failed to serialize layout for caching")?
			.encode();

		let row = sqlx::query!(
			r#"
INSERT INTO package_cache (id, inspection, layout, checksum)
VALUES (?1, X'', ?2, ?3)
ON CONFLICT(id) DO UPDATE SET
    layout = iif(checksum != excluded.checksum, layout, excluded.layout),
    checksum = COALESCE(checksum, excluded.checksum)
RETURNING checksum AS "checksum?: sqlx::types::Text<Hash>"
            "#,
			package_id.to_string(),
			layout_bytes,
			checksum.map(sqlx::types::Text),
		)
		.fetch_one(&self.pool)
		.await?;

		if let Some(actual) = checksum {
			verify_checksum(package_id, row.checksum.map(|c| c.0), actual)?;
		}

		Ok(())
	}

	pub async fn list_cached_packages(
		&self,
	) -> anyhow::Result<
		CacheManageStream<
			impl Stream<Item = anyhow::Result<(PackageId, Option<CasPackageLayoutManifest>)>>,
		>,
	> {
		self.migrate().await?;

		// a separate connection so we can safely delete as we read. possible due to WAL mode
		let delete_conn = self
			.pool
			.acquire()
			.await
			.context("failed to acquire connection for deleting cached packages")?;

		let rows = sqlx::query!("SELECT id, layout FROM package_cache")
			.fetch(&self.pool)
			.map(|result| {
				let row = result.context("failed to fetch cached package")?;

				let package_id = row
					.id
					.parse()
					.map_err(|e| anyhow::format_err!("failed to parse cached package id: {e}"))?;

				let layout = if row.layout.is_empty() {
					None
				} else {
					let layout = cbor_core::Value::decode_owned(row.layout)
						.context("failed to decode cached layout")?
						.deserialized()
						.context("failed to deserialize cached layout")?;

					Some(layout)
				};

				Ok((package_id, layout))
			});

		Ok(CacheManageStream {
			stream: rows,
			delete_conn,
			current_item: None,
		})
	}

	fn cas_blobs_dir(&self) -> PathBuf {
		self.vfs.cas_dir.join("by_algorithm")
	}

	fn blob_path(&self, algo: HashAlgorithm, hash_bytes: &[u8]) -> Box<Path> {
		let hash = Hash::new(algo, hash_bytes).unwrap().encoded();
		let (prefix, rest) = hash.split_at(2);
		self.cas_blobs_dir()
			.join(algo.to_string())
			.join(prefix)
			.join(rest)
			.into()
	}

	async fn copy_existing_package_to(
		&self,
		manifest: &CasPackageLayoutManifest,
		immutable: bool,
		destination: &VfsPath,
		filter: &PlaceFilter,
	) -> io::Result<()> {
		let temp_path = unique_tmp_path(&self.vfs.cas_dir);
		let destination = self.vfs.project_dir.join(destination);

		tokio::fs::create_dir_all(&temp_path)
			.await
			.map_err(|e| contextualize_io_error(e, &temp_path))?;

		for (path, entry) in &manifest.entries {
			if !filter.allows(path, entry.is_none()) {
				continue;
			}

			let dest_path = temp_path.join(path);

			let dir_path = match entry {
				None => Some(&*dest_path),
				Some(_) => dest_path.parent(),
			};

			if let Some(dir_path) = dir_path {
				tokio::fs::create_dir_all(dir_path)
					.await
					.map_err(|e| contextualize_io_error(e, dir_path))?;
			}

			if let Some(hash) = entry {
				let src_path = self.blob_path(manifest.hash_algorithm, hash);

				if immutable {
					tokio::fs::hard_link(&src_path, &dest_path)
						.await
						.map_err(|e| contextualize_io_error(e, &dest_path))?;
				} else {
					tokio::fs::copy(&src_path, &dest_path)
						.await
						.map_err(|e| contextualize_io_error(e, &dest_path))?;
				}
			}
		}

		if let Some(parent) = destination.parent() {
			tokio::fs::create_dir_all(parent)
				.await
				.map_err(|e| contextualize_io_error(e, parent))?;
		}

		let replaced = unique_tmp_path(&self.vfs.cas_dir);
		let had_previous = match tokio::fs::rename(&destination, &replaced).await {
			Ok(()) => true,
			Err(e) if e.kind() == io::ErrorKind::NotFound => false,
			Err(e) => return Err(contextualize_io_error(e, &destination)),
		};

		if let Err(e) = tokio::fs::rename(&temp_path, &destination).await {
			if had_previous {
				let _ = tokio::fs::rename(&replaced, &destination).await;
			}

			return Err(contextualize_io_error(e, &destination));
		}

		if had_previous && let Err(e) = tokio::fs::remove_dir_all(&replaced).await {
			tracing::warn!(
				"failed to remove replaced directory `{}`: {e}",
				replaced.display()
			);
		}

		Ok(())
	}
}

impl FsStore {
	pub async fn get_or_fetch(
		self: &Arc<Self>,
		package: &PackageId,
		reporter: &dyn DownloadProgressReporter,
		fetch: impl AsyncFnOnce(&mut CasPackageStorer) -> anyhow::Result<()>,
	) -> Result<Box<dyn PackageTree>, SourceError> {
		let (cached, _) = self
			.get_cached_layout(package)
			.await
			.map_err(io::Error::other)?;

		if let Some(manifest) = cached {
			return Ok(Box::new(CasTree {
				store: self.clone(),
				manifest: Arc::new(manifest),
			}));
		}

		reporter.report_start();

		let mut storer = self.storer(package);

		fetch(&mut storer).await?;

		Ok(storer.commit(None).await?)
	}

	pub async fn get_or_fetch_archive(
		self: &Arc<Self>,
		package: &PackageId,
		reporter: &dyn DownloadProgressReporter,
		security: &mut DependencySecurityData,
		fetch: impl AsyncFnOnce(
			DependencySecurityData,
			&mut CasPackageStorer,
		) -> anyhow::Result<DependencySecurityData>,
	) -> Result<Box<dyn PackageTree>, SourceError> {
		let (cached, checksum) = self
			.get_cached_layout(package)
			.await
			.map_err(io::Error::other)?;

		if let Some(checksum) = checksum {
			verify_checksum(package, security.checksum, checksum)?;
		}

		security.checksum = security.checksum.or(checksum);

		if let Some(manifest) = cached {
			return Ok(Box::new(CasTree {
				store: self.clone(),
				manifest: Arc::new(manifest),
			}));
		}

		reporter.report_start();

		let mut storer = self.storer(package);
		*security = fetch(security.clone(), &mut storer).await?;
		Ok(storer.commit(security.checksum).await?)
	}

	fn storer(self: &Arc<Self>, package: &PackageId) -> CasPackageStorer {
		CasPackageStorer {
			tmp_file_path: unique_tmp_path(&self.vfs.cas_dir),
			store: self.clone(),
			package_id: package.clone(),
			manifest: CasPackageLayoutManifest {
				hash_algorithm: HashAlgorithm::default(),
				entries: BTreeMap::new(),
			},
			current_file: None,
		}
	}
}

#[derive(Debug)]
struct CasTree {
	store: Arc<FsStore>,
	manifest: Arc<CasPackageLayoutManifest>,
}

#[async_trait]
impl PackageTree for CasTree {
	async fn place_into(
		&self,
		at: &VfsPath,
		intent: Intent,
		filter: &PlaceFilter,
	) -> io::Result<()> {
		self.store
			.copy_existing_package_to(&self.manifest, intent != Intent::Mutable, at, filter)
			.await
	}
}

pub(crate) struct CasPackageStorer {
	store: Arc<FsStore>,
	package_id: PackageId,

	manifest: CasPackageLayoutManifest,

	tmp_file_path: Box<Path>,
	current_file: Option<CasFileWriter>,
}

impl CasPackageStorer {
	pub(crate) fn directory_at(&mut self, path: VfsPath) {
		self.manifest.entries.insert(path, None);
	}

	pub(crate) async fn file_at<'a>(
		&'a mut self,
		path: VfsPath,
		size_hint: u64,
	) -> io::Result<&'a mut (dyn futures::io::AsyncWrite + Unpin + Send + 'a)> {
		let file = self.flush_current().await?;

		let file = match file {
			Some(mut file) => {
				file.seek(io::SeekFrom::Start(0))
					.await
					.map_err(|e| contextualize_io_error(e, &self.tmp_file_path))?;

				file
			}
			None => tokio::fs::File::create_new(&self.tmp_file_path)
				.await
				.map_err(|e| contextualize_io_error(e, &self.tmp_file_path))?,
		};

		file.set_len(size_hint)
			.await
			.map_err(|e| contextualize_io_error(e, &self.tmp_file_path))?;

		let file = self.current_file.insert(CasFileWriter {
			hasher: self.manifest.hash_algorithm.hasher(),
			handle: file.compat_write(),
			written: 0,
			path,
		});

		Ok(file)
	}

	async fn commit(mut self, checksum: Option<Hash>) -> io::Result<Box<dyn PackageTree>> {
		if let Some(leftover) = self.flush_current().await? {
			drop(leftover);
			match tokio::fs::remove_file(&self.tmp_file_path).await {
				Ok(()) => {}
				Err(e) if e.kind() == io::ErrorKind::NotFound => {}
				Err(e) => return Err(contextualize_io_error(e, &self.tmp_file_path)),
			}
		}

		self.store
			.cache_layout(&self.package_id, &self.manifest, checksum)
			.await
			.map_err(io::Error::other)?;

		Ok(Box::new(CasTree {
			store: self.store,
			manifest: Arc::new(self.manifest),
		}))
	}
}

impl CasPackageStorer {
	async fn flush_current(&mut self) -> io::Result<Option<tokio::fs::File>> {
		let Some(writer) = self.current_file.take() else {
			return Ok(None);
		};

		let hash = writer.hasher.finalize();
		let file_path = self.store.blob_path(hash.algorithm(), hash.bytes());

		self.manifest
			.entries
			.insert(writer.path, Some(hash.bytes().into()));

		let mut handle = writer.handle.into_inner();

		handle
			.set_len(writer.written)
			.await
			.map_err(|e| contextualize_io_error(e, &self.tmp_file_path))?;

		handle
			.flush()
			.await
			.map_err(|e| contextualize_io_error(e, &self.tmp_file_path))?;

		if let Some(parent) = file_path.parent() {
			tokio::fs::create_dir_all(parent)
				.await
				.map_err(|e| contextualize_io_error(e, parent))?;
		}

		match tokio::fs::rename(&self.tmp_file_path, file_path).await {
			Ok(_) => {
				drop(handle);

				Ok(None)
			}
			Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Some(handle)),
			Err(e) => Err(contextualize_io_error(e, &self.tmp_file_path)),
		}
	}
}

struct CasFileWriter {
	hasher: RuntimeHasher,
	handle: Compat<tokio::fs::File>,
	written: u64,
	path: VfsPath,
}

impl futures::io::AsyncWrite for CasFileWriter {
	fn poll_write(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		buf: &[u8],
	) -> Poll<std::io::Result<usize>> {
		let handle = Pin::new(&mut self.handle);
		let written = futures::ready!(handle.poll_write(cx, buf))?;
		self.hasher.update(&buf[..written]);
		self.written += written as u64;
		Poll::Ready(Ok(written))
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		let handle = Pin::new(&mut self.handle);
		handle.poll_flush(cx)
	}

	fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		let handle = Pin::new(&mut self.handle);
		handle.poll_close(cx)
	}
}

impl FsStore {
	pub async fn remove_unused_hashes(&self) -> anyhow::Result<HashSet<Hash>> {
		fn traverse(
			dir: PathBuf,
			algorithm: HashAlgorithm,
			accumulated: Arc<str>,
		) -> BoxFuture<'static, anyhow::Result<HashSet<Hash>>> {
			async move {
				let stream = match read_dir_stream(&dir).await {
					Ok(s) => s,
					Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
						return Ok(Default::default());
					}
					Err(e) => return Err(e).context("failed to read hash directory"),
				};

				let mut tasks = stream
					.map(|entry| {
						let accumulated = accumulated.clone();
						async move {
							let entry = entry.context("failed to read dir entry")?;
							let name = entry.file_name();
							let component = name
								.to_str()
								.context("non-UTF-8 hash component")?
								.to_owned();
							let accumulated: Arc<str> = format!("{accumulated}{component}").into();
							let path = entry.path();

							let file_type =
								entry.file_type().await.context("failed to get file type")?;

							if file_type.is_dir() {
								return traverse(path, algorithm, accumulated).await;
							}

							let nlinks = get_nlinks(&path)
								.await
								.context("failed to count file usage")?;
							if nlinks > 1 {
								return Ok(HashSet::new());
							}

							let hash = Hash::from_encoded(algorithm, &accumulated)
								.context("failed to decode hash from path")?;

							tokio::fs::remove_file(&path).await.with_context(|| {
								format!("failed to remove unused file at `{}`", path.display())
							})?;

							if let Some(parent) = path.parent() {
								remove_empty_dir(parent).await?;
							}

							Ok(HashSet::from([hash]))
						}
					})
					.collect::<JoinSet<anyhow::Result<_>>>()
					.await;

				let mut removed_hashes = HashSet::new();
				while let Some(result) = tasks.join_next().await {
					removed_hashes.extend(result.unwrap()?);
				}

				Ok(removed_hashes)
			}
			.boxed()
		}

		let mut res = HashSet::new();

		let tasks = match read_dir_stream(&self.cas_blobs_dir()).await {
			Ok(tasks) => tasks,
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(res),
			Err(e) => return Err(e).context("failed to read cas directory"),
		};

		let mut tasks = tasks
			.map(|algorithm_entry| async move {
				let algorithm_entry = algorithm_entry.context("failed to read cas dir entry")?;
				let algorithm = algorithm_entry.file_name();
				let algorithm = algorithm.to_str().context("non-UTF-8 cas algorithm name")?;

				let Ok(algorithm) = HashAlgorithm::from_str(algorithm) else {
					tracing::warn!("skipping unrecognized hash algorithm directory `{algorithm}`");
					return Ok(None);
				};

				let removed_hashes =
					traverse(algorithm_entry.path(), algorithm, Default::default()).await?;

				Ok(Some(removed_hashes))
			})
			.collect::<JoinSet<anyhow::Result<_>>>()
			.await;

		while let Some(removed_hashes) = tasks.join_next().await {
			let Some(removed_hashes) = removed_hashes.unwrap()? else {
				continue;
			};

			res.extend(removed_hashes);
		}

		Ok(res)
	}
}

async fn read_dir_stream(
	dir: &Path,
) -> std::io::Result<impl Stream<Item = std::io::Result<tokio::fs::DirEntry>> + use<>> {
	let mut read_dir = tokio::fs::read_dir(dir).await?;

	Ok(try_stream!({
		while let Some(entry) = read_dir.next_entry().await? {
			yield entry;
		}
	}))
}

async fn remove_empty_dir(path: &Path) -> anyhow::Result<()> {
	match tokio::fs::remove_dir(path).await {
		Ok(_) => {}
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
		Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
		Err(e) => {
			return Err(e)
				.with_context(|| format!("failed to remove directory `{}`", path.display()));
		}
	}

	Ok(())
}

async fn get_nlinks(path: &Path) -> anyhow::Result<u64> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt as _;
		let metadata = tokio::fs::metadata(path).await?;
		Ok(metadata.nlink())
	}
	#[cfg(windows)]
	{
		use std::os::windows::ffi::OsStrExt as _;
		use windows::Win32::Foundation::CloseHandle;
		use windows::Win32::Storage::FileSystem::CreateFileW;
		use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
		use windows::Win32::Storage::FileSystem::FILE_GENERIC_READ;
		use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
		use windows::Win32::Storage::FileSystem::GetFileInformationByHandle;
		use windows::Win32::Storage::FileSystem::OPEN_EXISTING;
		use windows::core::PWSTR;

		let path = path.to_path_buf();
		tokio::task::spawn_blocking(move || unsafe {
			let handle = CreateFileW(
				PWSTR(
					path.as_os_str()
						.encode_wide()
						.chain(std::iter::once(0))
						.collect::<Vec<_>>()
						.as_mut_ptr(),
				),
				FILE_GENERIC_READ.0,
				FILE_SHARE_READ,
				None,
				OPEN_EXISTING,
				FILE_ATTRIBUTE_NORMAL,
				None,
			)?;

			let mut info =
				windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION::default();
			let res = GetFileInformationByHandle(handle, &mut info);
			CloseHandle(handle)?;
			res?;

			Ok(info.nNumberOfLinks as u64)
		})
		.await
		.unwrap()
	}
	#[cfg(not(any(unix, windows)))]
	{
		compile_error!("unsupported platform");
	}
}

pub struct CacheManageStream<S> {
	stream: S,
	delete_conn: sqlx::pool::PoolConnection<sqlx::Sqlite>,
	current_item: Option<PackageId>,
}

impl<S: Stream<Item = anyhow::Result<(PackageId, Option<CasPackageLayoutManifest>)>> + Unpin>
	CacheManageStream<S>
{
	pub async fn next(
		&mut self,
	) -> anyhow::Result<Option<(&'_ PackageId, Option<CasPackageLayoutManifest>)>> {
		let item = self.stream.next().await.transpose()?;
		let Some((package_id, layout)) = item else {
			self.current_item = None;
			return Ok(None);
		};

		let current_item = self.current_item.insert(package_id);
		Ok(Some((current_item, layout)))
	}

	pub async fn delete_current_item(&mut self) -> anyhow::Result<()> {
		let Some(package_id) = self.current_item.take() else {
			anyhow::bail!("no current item to delete");
		};

		sqlx::query!(
			"DELETE FROM package_cache WHERE id = ?1",
			package_id.to_string()
		)
		.execute(&mut *self.delete_conn)
		.await
		.context("failed to delete cached package")?;

		Ok(())
	}
}

impl FsStore {
	pub(crate) async fn cached_inspect(
		&self,
		package_id: &PackageId,
		inspect: impl Future<Output = anyhow::Result<InspectResult>>,
	) -> Result<InspectResult, SourceError> {
		self.migrate().await?;
		if let (Some(inspect_result), _) = self.get_cached_inspect(package_id).await? {
			tracing::debug!("cache hit");
			return Ok(inspect_result);
		}

		tracing::debug!("cache miss");

		let inspect_result = inspect.await?;
		self.cache_inspect(package_id, &inspect_result, None)
			.await
			.context("failed to cache InspectResult")?;
		Ok(inspect_result)
	}

	pub(crate) async fn cached_inspect_archive(
		&self,
		package_id: &PackageId,
		security: &mut DependencySecurityData,
		inspect: impl AsyncFnOnce(
			DependencySecurityData,
		) -> anyhow::Result<(InspectResult, DependencySecurityData)>,
	) -> Result<InspectResult, SourceError> {
		self.migrate().await?;
		let (cached, checksum) = self.get_cached_inspect(package_id).await?;
		if let Some(checksum) = checksum {
			verify_checksum(package_id, security.checksum, checksum)?;
		}
		security.checksum = security.checksum.or(checksum);

		if let Some(inspect_result) = cached {
			tracing::debug!("cache hit");
			return Ok(inspect_result);
		}

		tracing::debug!("cache miss");

		let (inspect_result, actual) = inspect(security.clone()).await?;
		self.cache_inspect(package_id, &inspect_result, actual.checksum)
			.await
			.context("failed to cache InspectResult")?;
		*security = actual;
		Ok(inspect_result)
	}

	pub(crate) async fn cache_resolved(
		self: &Arc<Self>,
		result: ResolveResult,
	) -> Result<ResolveResult, SourceError> {
		let stream = match result {
			ResolveResult::Found(stream) => stream,
			ResolveResult::Elsewhere(sources) => return Ok(ResolveResult::Elsewhere(sources)),
		};

		let store = self.clone();
		store.migrate().await?;
		let stream = stream.then(move |result| {
			let store = store.clone();
			async move {
				let (package_id, inspect_result) = result?;

				if let Some(inspect_result) = inspect_result.as_ref() {
					store
						.cache_inspect(&package_id, inspect_result, None)
						.await?;
				}

				Ok((package_id, inspect_result))
			}
		});

		Ok(ResolveResult::Found(stream.boxed()))
	}
}

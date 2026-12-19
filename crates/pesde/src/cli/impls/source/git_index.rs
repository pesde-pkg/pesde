use std::fmt::Debug;
use std::num::NonZero;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use bstr::BString;
use gix::remote::Direction;
use gix::remote::fetch::Shallow;
use itertools::Itertools as _;
use pesde::Url;
use tokio::task::spawn_blocking;
use tokio::try_join;
use tracing::instrument;

#[derive(Debug, Clone, Copy)]
pub struct RefreshOptions {
	shallow_depth: Option<NonZero<u32>>,
	refspecs: &'static [&'static str],
}

impl RefreshOptions {
	pub const INDEX: Self = Self {
		shallow_depth: Some(NonZero::new(1).unwrap()),
		refspecs: &["+HEAD:refs/pesde/head"],
	};

	pub const FULL: Self = Self {
		shallow_depth: None,
		refspecs: &[
			"+HEAD:refs/pesde/head",
			"+refs/heads/*:refs/heads/*",
			"+refs/tags/*:refs/tags/*",
		],
	};

	fn shallow(self) -> Shallow {
		match self.shallow_depth {
			Some(depth) => Shallow::DepthAtRemote(depth),
			None => Shallow::NoChange,
		}
	}
}

#[instrument(skip_all, level = "debug")]
pub async fn refresh_git_repo(
	path: PathBuf,
	tmp_dir: &Path,
	repo_url: Url,
	options: RefreshOptions,
) -> anyhow::Result<()> {
	if tokio::fs::try_exists(&path)
		.await
		.with_context(|| format!("error checking if path exists: {}", path.display()))?
	{
		let context = path.clone();

		spawn_blocking(move || {
			let repo = gix::open_opts(&path, gix::open::Options::isolated())?;
			let remote = repo
				.find_default_remote(Direction::Fetch)
				.context("no default remote found in repository")??;

			remote
				.connect(Direction::Fetch)
				.context("error connecting to remote repository")?
				.prepare_fetch(gix::progress::Discard, Default::default())
				.context("error preparing fetch from remote repository")?
				.with_shallow(options.shallow())
				.receive(gix::progress::Discard, &false.into())
				.context("error reading from remote repository")?;

			anyhow::Ok(())
		})
		.await
		.unwrap()
		.with_context(|| {
			format!(
				"error refreshing git repository of {} at path: {}",
				repo_url,
				context.display()
			)
		})?;

		return Ok(());
	}

	let url = gix::Url::try_from(repo_url.as_str()).context("error parsing git url")?;
	let tmp_dir_og = tmp_dir.join(format!("clone-{}", rand::random::<u64>()));

	try_join!(
		async {
			if let Some(parent) = path.parent() {
				tokio::fs::create_dir_all(&parent).await?;
			}

			Ok(())
		},
		tokio::fs::create_dir_all(&tmp_dir),
	)?;

	let tmp_dir = tmp_dir_og.clone();
	spawn_blocking(move || {
		gix::clone::PrepareFetch::new(
			url,
			tmp_dir_og,
			gix::create::Kind::Bare,
			gix::create::Options::default(),
			gix::open::Options::isolated(),
		)
		.context("error preparing clone of git repository")?
		.with_shallow(options.shallow())
		.configure_remote(move |mut remote| {
			remote.replace_refspecs(options.refspecs.iter().copied(), Direction::Fetch)?;
			Ok(remote)
		})
		.fetch_only(gix::progress::Discard, &false.into())
		.context("error fetching git repository")
		.map(|_| ())
	})
	.await
	.unwrap()
	.with_context(|| {
		format!(
			"error cloning git repository of {} at path: {}",
			repo_url,
			tmp_dir.display()
		)
	})?;

	match tokio::fs::rename(tmp_dir, path).await {
		Ok(_) => {}
		Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
		Err(e) => Err(e).context("failed to refresh git repository")?,
	}

	Ok(())
}

#[instrument(skip(tree), ret, level = "trace")]
pub fn read_file<I: IntoIterator<Item = P> + Debug, P: ToString + PartialEq<gix::bstr::BStr>>(
	tree: &gix::Tree,
	file_path: I,
) -> anyhow::Result<Option<BString>> {
	let mut file_path_str = String::new();

	let entry = match tree.lookup_entry(file_path.into_iter().with_position().map(|(pos, path)| {
		file_path_str.push_str(path.to_string().as_str());
		if !pos.is_last {
			file_path_str.push('/');
		}

		path
	})) {
		Ok(Some(entry)) => entry,
		Ok(None) => return Ok(None),
		Err(e) => {
			return Err(e).context(format!("error looking up file {file_path_str} in git tree"));
		}
	};

	let object = match entry.object() {
		Ok(object) => object,
		Err(e) => {
			return Err(e).context(format!(
				"error looking up object for file {file_path_str} in git tree"
			));
		}
	};

	let mut blob = object.into_blob();
	let data = std::mem::take(&mut blob.data);
	Ok(Some(BString::new(data)))
}

#[instrument(skip(repo), level = "trace")]
pub(crate) fn root_tree(repo: &gix::Repository) -> anyhow::Result<gix::Tree<'_>> {
	let path = repo.path().to_path_buf();

	repo.find_reference("refs/pesde/head")
		.with_context(|| {
			format!(
				"error finding fetched HEAD ref in repository at {}",
				path.display()
			)
		})?
		.into_fully_peeled_id()
		.with_context(|| {
			format!(
				"error peeling fetched HEAD ref in repository at {}",
				path.display()
			)
		})?
		.object()
		.with_context(|| {
			format!(
				"error reading HEAD object in repository at {}",
				path.display()
			)
		})?
		.peel_to_tree()
		.with_context(|| {
			format!(
				"error peeling HEAD to tree in repository at {}",
				path.display()
			)
		})
}

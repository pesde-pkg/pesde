use crate::Error;
use crate::Importer;
use crate::Project;
use crate::registry::manifest::Alias;
use crate::source::PackageId;
use futures::AsyncWrite;
use futures::AsyncWriteExt as _;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Debug;
use std::pin::Pin;

/// Hooks are scripts, except they are not meant to be manually executed.
/// Because of this, adding new hooks is not a breaking change; they are a fixed set,
/// using them as general purpose scripts is not allowed.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[non_exhaustive]
#[serde(default)]
pub struct Hooks {
	#[serde(skip_serializing_if = "str::is_empty")]
	pub pre_install: Box<str>,
	#[serde(skip_serializing_if = "str::is_empty")]
	pub post_install: Box<str>,
}

pub struct RunningHook {
	pub stdin: Pin<Box<dyn AsyncWrite + Send>>,
	pub output:
		BoxFuture<'static, Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync + 'static>>>,
}

pub trait HookRunner: Send + Sync + Debug {
	fn run(
		&self,
		importer: &Importer,
		script: &str,
	) -> Result<RunningHook, Box<dyn std::error::Error + Send + Sync + 'static>>;
}

pub(crate) trait Hook {
	const NAME: &'static str;

	type Input;
	type Output;

	fn script(hooks: &Hooks) -> &str;

	fn encode(
		input: &Self::Input,
	) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync + 'static>>;

	fn decode(
		output: &[u8],
	) -> Result<Self::Output, Box<dyn std::error::Error + Send + Sync + 'static>>;
}

pub(crate) struct PreInstallHook;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PreInstallPackage {
	pub(crate) aliases: HashSet<Alias>,
	pub(crate) dependencies: HashMap<Alias, PackageId>,
	pub(crate) dir: Option<Box<str>>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PreInstallInput {
	pub(crate) importer: Importer,
	pub(crate) packages: HashMap<PackageId, PreInstallPackage>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Placement {
	#[default]
	Copy,
	Manual,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PreInstallOutput {
	pub(crate) placements: HashMap<PackageId, Placement>,
}

impl Hook for PreInstallHook {
	const NAME: &'static str = "pre_install";

	type Input = PreInstallInput;
	type Output = PreInstallOutput;

	fn script(hooks: &Hooks) -> &str {
		&hooks.pre_install
	}

	fn encode(
		input: &Self::Input,
	) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync + 'static>> {
		encode_json(input)
	}

	fn decode(
		output: &[u8],
	) -> Result<Self::Output, Box<dyn std::error::Error + Send + Sync + 'static>> {
		decode_json(output)
	}
}

pub(crate) struct PostInstallHook;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PostInstallPackage {
	pub(crate) aliases: HashSet<Alias>,
	pub(crate) install_dir: Box<str>,
	pub(crate) files_dir: Box<str>,
	#[serde(skip_serializing_if = "str::is_empty")]
	pub(crate) require_path: Box<str>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PostInstallShim {
	pub(crate) package: PackageId,
	pub(crate) alias: Alias,
	pub(crate) dependency: PackageId,
	pub(crate) path: Box<str>,
	pub(crate) require_path: Box<str>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PostInstallInput {
	pub(crate) importer: Importer,
	pub(crate) dependencies_dir: Box<str>,
	pub(crate) packages: HashMap<PackageId, PostInstallPackage>,
	pub(crate) shims: Box<[PostInstallShim]>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PostInstallOutput {
	pub(crate) files: HashMap<Box<str>, Box<str>>,
	pub(crate) shims: HashMap<Box<str>, Box<str>>,
}

impl Hook for PostInstallHook {
	const NAME: &'static str = "post_install";

	type Input = PostInstallInput;
	type Output = PostInstallOutput;

	fn script(hooks: &Hooks) -> &str {
		&hooks.post_install
	}

	fn encode(
		input: &Self::Input,
	) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync + 'static>> {
		encode_json(input)
	}

	fn decode(
		output: &[u8],
	) -> Result<Self::Output, Box<dyn std::error::Error + Send + Sync + 'static>> {
		decode_json(output)
	}
}

impl Project {
	pub(crate) async fn run_hook<H: Hook>(
		&self,
		importer: &Importer,
		input: &H::Input,
	) -> crate::Result<Option<H::Output>> {
		let manifest = self.member(importer.clone()).deser_manifest().await?;
		let script = H::script(&manifest.hooks);
		let Some(runner) = self.hook_runner().filter(|_| !script.is_empty()) else {
			return Ok(None);
		};

		let fail = |e: Box<dyn std::error::Error + Send + Sync + 'static>| {
			Error::hook(e, importer.clone(), H::NAME)
		};

		let input = H::encode(input).map_err(fail)?;
		let RunningHook { mut stdin, output } = runner.run(importer, script).map_err(fail)?;

		let write = async move {
			let result = async {
				stdin.write_all(&input).await?;
				stdin.close().await
			}
			.await;
			drop(stdin);

			match result {
				Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
				result => result.map_err(std::io::Error::into),
			}
		};

		let (_, output) = futures::try_join!(write, output).map_err(fail)?;

		Ok(Some(H::decode(&output).map_err(fail)?))
	}
}

fn encode_json(
	input: &impl Serialize,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync + 'static>> {
	Ok(serde_json::to_vec(input)?)
}

fn decode_json<T: DeserializeOwned + Default>(
	output: &[u8],
) -> Result<T, Box<dyn std::error::Error + Send + Sync + 'static>> {
	if output.trim_ascii().is_empty() {
		return Ok(T::default());
	}

	Ok(serde_json::from_slice(output)?)
}

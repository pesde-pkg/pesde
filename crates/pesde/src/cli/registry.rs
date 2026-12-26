use std::array;
use std::collections::HashMap;
use std::fmt::Debug;
use std::fmt::Display;
use std::sync::Arc;

use anyhow::Context as _;
use async_stream::try_stream;
use bstr::BString;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream::BoxStream;
use merkle_bplustree::TreeConfig;
use merkle_bplustree::hasher::Hasher;
use merkle_bplustree::proof::range::RangeVerifier as _;
use merkle_bplustree::proof::range::range_verifier;
use pesde::Url;
use pesde::bounded::BoundedSlice;
use pesde::bounded::BoundedStr;
use pesde::hash::Hash;
use pesde::registry::*;
use pesde::reporters::DownloadProgressReporter;
use pesde::signature::PublicKey;
use reqwest::Method;
use reqwest::RequestBuilder;
use reqwest::Response;
use reqwest::header::AUTHORIZATION;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::AsyncBufReadExt as _;
use tokio::io::BufReader;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio_util::io::StreamReader;

use crate::cli::reporters::response_to_async_buf_read;
use crate::cli::rootless_url;
use crate::cli::url_component_encode;

pub trait ClientTree: TreeConfig + Serialize + DeserializeOwned + Copy {
	const NAME: &'static str;

	fn root_hash(&self) -> &CurrentHash;
}

macro_rules! client_tree {
	($ty:ty, $name:literal) => {
		impl ClientTree for $ty {
			const NAME: &'static str = $name;

			fn root_hash(&self) -> &CurrentHash {
				&self.0
			}
		}
	};
}

client_tree!(ScopeMembersTree, "scope_members");
client_tree!(PackageVersionsTree, "package_versions");
client_tree!(PackageDeprecationsTree, "package_deprecations");

#[expect(dead_code)]
pub enum TreeUpdate<T: TreeConfig> {
	Insert { key: T::Key, value: T::Value },
	Update { key: T::Key, value: T::Value },
	Set { key: T::Key, value: T::Value },
	Remove { key: T::Key },
	RemoveIfPresent { key: T::Key },
}

#[derive(Debug)]
pub struct RegistryClient {
	url: Url,
	reqwest: reqwest::Client,
	network_concurrency: Arc<Semaphore>,
	authorization: Option<Box<[u8]>>,
	api: OnceCell<UnderstoodApiVersion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnderstoodApiVersion {
	// v2 actually is the first version of the transparency log-based registry design
	// v1 and v0 are the "legacy_pesde" registry design
	V2,
}

impl RegistryClient {
	pub fn new(
		url: Url,
		reqwest: reqwest::Client,
		network_concurrency: Arc<Semaphore>,
		authorization: Option<Box<[u8]>>,
	) -> Self {
		Self {
			url,
			reqwest,
			network_concurrency,
			authorization,
			api: OnceCell::new(),
		}
	}

	async fn api(&self) -> anyhow::Result<UnderstoodApiVersion> {
		Ok(*self
			.api
			.get_or_try_init(|| async {
				let _permit = self.network_concurrency.acquire().await?;

				let mut request = self
					.reqwest
					.request(Method::GET, format!("{}/api", rootless_url(&self.url)));
				if let Some(authorization) = &self.authorization {
					request = request.header(AUTHORIZATION, authorization.as_ref());
				}

				let response = request
					.send()
					.await
					.context("failed to send request to registry")?;
				let response = error_for_status_with_info(response).await?;

				let api_config: ApiConfig = response
					.json()
					.await
					.context("failed to parse response from registry")?;

				let api = std::range::RangeInclusive {
					start: api_config.api_versions[0],
					last: api_config.api_versions[1],
				};
				api.iter()
					.rev()
					.find_map(|v| match v {
						2 => Some(UnderstoodApiVersion::V2),
						_ => None,
					})
					.context("registry does not support any understood API versions")
			})
			.await?)
	}

	pub fn url(&self) -> &Url {
		&self.url
	}

	async fn request<P: Display>(
		&self,
		method: Method,
		path: impl FnOnce(UnderstoodApiVersion) -> P,
	) -> anyhow::Result<RequestBuilder> {
		let api = self.api().await?;

		let url = format!(
			"{}/api/v{}/{}",
			rootless_url(&self.url),
			match api {
				UnderstoodApiVersion::V2 => 2u8,
			},
			path(api),
		);
		let mut request = self.reqwest.request(method, url);

		if let Some(authorization) = &self.authorization {
			request = request.header(AUTHORIZATION, authorization.as_ref());
		}

		Ok(request)
	}

	async fn fetch_no_error(
		&self,
		request: RequestBuilder,
	) -> anyhow::Result<(SemaphorePermit<'_>, Response)> {
		let permit = self.network_concurrency.acquire().await?;
		let response = request
			.send()
			.await
			.context("failed to send request to registry")?;

		Ok((permit, response))
	}

	async fn fetch(
		&self,
		request: RequestBuilder,
	) -> anyhow::Result<(SemaphorePermit<'_>, Response)> {
		let (permit, response) = self.fetch_no_error(request).await?;
		let response = error_for_status_with_info(response).await?;

		Ok((permit, response))
	}

	pub async fn scope_head(
		&self,
		scope_id: &ScopeId,
	) -> anyhow::Result<Option<LogHeadResponse<ScopeEntryPayload>>> {
		// TODO: check transparency log consistency & inclusion proofs
		let (_permit, response) = self
			.fetch_no_error(
				self.request(Method::GET, |api| match api {
					UnderstoodApiVersion::V2 => format!(
						"scope/{}/log/head",
						url_component_encode(&scope_id.to_string())
					),
				})
				.await?,
			)
			.await?;

		if response.status() == reqwest::StatusCode::NOT_FOUND {
			Ok(None)
		} else {
			let head = error_for_status_with_info(response)
				.await
				.context("registry returned an error response")?
				.json::<LogHeadResponse<ScopeEntryPayload>>()
				.await
				.context("failed to parse response from registry")?;

			Ok(Some(head))
		}
	}

	pub async fn post_scope_entry(
		&self,
		payload: &impl Serialize,
	) -> anyhow::Result<Entry<ScopeEntryPayload>> {
		let (_permit, response) = self
			.fetch(
				self.request(Method::POST, |api| match api {
					UnderstoodApiVersion::V2 => "scope/log/entry",
				})
				.await?
				.json(payload),
			)
			.await?;

		response
			.json()
			.await
			.context("failed to parse response from registry")
	}

	pub async fn set_email(&self, payload: &Signed<SetEmail>) -> anyhow::Result<()> {
		let request = self
			.request(Method::PUT, |api| match api {
				UnderstoodApiVersion::V2 => "key/email",
			})
			.await?
			.json(payload);
		let _ = self.fetch(request).await?;

		Ok(())
	}

	pub async fn email(&self, payload: &Signed<ReadEmail>) -> anyhow::Result<EmailResponse> {
		let request = self
			.request(Method::QUERY, |api| match api {
				UnderstoodApiVersion::V2 => "key/email",
			})
			.await?
			.json(payload);
		let (_permit, response) = self.fetch(request).await?;

		response
			.json()
			.await
			.context("failed to parse response from registry")
	}

	pub async fn set_label(&self, payload: &Signed<SetLabel>) -> anyhow::Result<()> {
		let request = self
			.request(Method::PUT, |api| match api {
				UnderstoodApiVersion::V2 => "scope/label",
			})
			.await?
			.json(payload);
		let _ = self.fetch(request).await?;

		Ok(())
	}

	pub async fn labels(
		&self,
		payload: &Signed<ReadLabels>,
	) -> anyhow::Result<HashMap<PublicKey, BoundedStr<MAX_LABEL_LEN>>> {
		let request = self
			.request(Method::QUERY, |api| match api {
				UnderstoodApiVersion::V2 => "scope/labels",
			})
			.await?
			.json(payload);
		let (_permit, response) = self.fetch(request).await?;

		response
			.json()
			.await
			.context("failed to parse response from registry")
	}

	pub async fn publish_package(
		&self,
		payload: Vec<u8>,
	) -> anyhow::Result<Entry<ScopeEntryPayload>> {
		let (_permit, response) = self
			.fetch(
				self.request(Method::POST, |api| match api {
					UnderstoodApiVersion::V2 => "package/publish",
				})
				.await?
				.body(payload),
			)
			.await?;

		response
			.json()
			.await
			.context("failed to parse response from registry")
	}

	pub async fn tree_entry<T: ClientTree>(
		&self,
		root: &T,
		key: &T::Key,
	) -> anyhow::Result<Option<T::Value>>
	where
		T::Key: Debug + Display + DeserializeOwned,
		T::Value: Debug + DeserializeOwned,
		T::Hasher: Hasher<T::Key, T::Value, Output = CurrentHash>,
	{
		let (_permit, response) = self
			.fetch(
				self.request(Method::GET, |api| match api {
					UnderstoodApiVersion::V2 => format!(
						"tree/{}/{}/entry/{}",
						T::NAME,
						url_component_encode(&root.root_hash().to_string()),
						url_component_encode(&key.to_string()),
					),
				})
				.await?,
			)
			.await?;
		let response: TreeEntryEndpointResponse<T> = response
			.json()
			.await
			.context("failed to parse response from registry")?;

		match response {
			TreeEntryEndpointResponse::Included { proof, value } => {
				if proof.verify(root.root_hash(), key, &value).is_err() {
					anyhow::bail!("failed to verify the {} tree proof", T::NAME);
				}

				Ok(Some(value))
			}
			TreeEntryEndpointResponse::Excluded { proof } => {
				if proof.verify(root.root_hash(), key).is_err() {
					anyhow::bail!("failed to verify the {} tree proof", T::NAME);
				}

				Ok(None)
			}
		}
	}

	pub async fn tree_entries<T: ClientTree + Send + 'static>(
		&self,
		root: &T,
	) -> anyhow::Result<BoxStream<'static, anyhow::Result<(T::Key, T::Value)>>>
	where
		T::Key: Debug + Send + DeserializeOwned + 'static,
		T::Value: Debug + Send + DeserializeOwned + 'static,
		T::Hasher: Hasher<T::Key, T::Value, Output = CurrentHash>,
	{
		let root = *root;

		let permit = self.network_concurrency.clone().acquire_owned().await?;
		let response = error_for_status_with_info(
			self.request(Method::GET, |api| match api {
				UnderstoodApiVersion::V2 => format!(
					"tree/{}/{}/entries",
					T::NAME,
					url_component_encode(&root.root_hash().to_string()),
				),
			})
			.await?
			.send()
			.await?,
		)
		.await?;

		let stream = try_stream! {
			let reader = StreamReader::new(response.bytes_stream().map_err(std::io::Error::other));
			let mut lines = BufReader::new(reader).lines();

			let mut verifier = range_verifier::<T, T::Key, _>(..);

			while let Some(line) = lines.next_line().await? {
				match serde_json::from_str::<TreeEntriesEndpointResponse<T>>(&line)? {
					TreeEntriesEndpointResponse::Entry { key, value } => {
						if verifier.push_entry(&key, &value).is_err() {
							Err(anyhow::anyhow!("failed to push an entry to the {} tree proof verifier", T::NAME))?;
						}

						yield (key, value);
					}
					TreeEntriesEndpointResponse::Node(node) => {
						if verifier.push_node(node).is_err() {
							Err(anyhow::anyhow!("failed to push a node to the {} tree proof verifier", T::NAME))?;
						}
					}
				}
			}

			if verifier.finish(root.root_hash()).is_err() {
				Err(anyhow::anyhow!("failed to verify the {} tree proof", T::NAME))?;
			}

			drop(permit);
		};

		Ok(stream.boxed())
	}

	pub async fn tree_transition<T: ClientTree, const N: usize>(
		&self,
		root: &T,
		updates: [TreeUpdate<T>; N],
	) -> anyhow::Result<T>
	where
		T::Key: Debug + Clone + Serialize + DeserializeOwned,
		T::Value: Debug + Clone + Serialize + DeserializeOwned,
		T::Hasher: Hasher<T::Key, T::Value, Output = CurrentHash>,
		T::Shaper: Default,
	{
		let operations: [TreeOperation<T>; N] = array::from_fn(|i| match &updates[i] {
			TreeUpdate::Insert { key, value }
			| TreeUpdate::Update { key, value }
			| TreeUpdate::Set { key, value } => TreeOperation::Modify {
				key: key.clone(),
				value: value.clone(),
			},
			TreeUpdate::Remove { key } | TreeUpdate::RemoveIfPresent { key } => {
				TreeOperation::Remove { key: key.clone() }
			}
		});

		let results = {
			let (_permit, response) = self
				.fetch(
					self.request(Method::QUERY, |api| match api {
						UnderstoodApiVersion::V2 => format!(
							"tree/{}/{}/transition",
							T::NAME,
							url_component_encode(&root.root_hash().to_string()),
						),
					})
					.await?
					.json(&operations[..]),
				)
				.await?;

			response
				.json::<BoundedSlice<TreeTransitionResult<T>, N>>()
				.await
				.context("failed to parse response from registry")?
				.into_inner()
		};
		anyhow::ensure!(
			results.len() == N,
			"registry returned an unexpected amount of results"
		);

		let shaper = T::Shaper::default();
		let mut current = *root;

		for (update, result) in updates.iter().zip(results) {
			match (update, result.operation) {
				(
					TreeUpdate::Insert { key, value }
					| TreeUpdate::Update { key, value }
					| TreeUpdate::Set { key, value },
					TreeTransitionOperationResult::Modified(proof),
				) => {
					let Ok(inserted) = proof.verify(
						current.root_hash(),
						result.root.root_hash(),
						key,
						value,
						&shaper,
					) else {
						anyhow::bail!("failed to verify proof of tree transition from registry");
					};

					match update {
						TreeUpdate::Insert { .. } if !inserted => {
							anyhow::bail!("the entry already exists in the {} tree", T::NAME)
						}
						TreeUpdate::Update { .. } if inserted => {
							anyhow::bail!("the entry doesn't exist in the {} tree", T::NAME)
						}
						_ => {}
					}
				}
				(
					TreeUpdate::Remove { key } | TreeUpdate::RemoveIfPresent { key },
					TreeTransitionOperationResult::Removed { proof, value_hash },
				) => {
					if proof
						.verify_hash(
							current.root_hash(),
							result.root.root_hash(),
							key,
							&value_hash,
							&shaper,
						)
						.is_err()
					{
						anyhow::bail!("failed to verify proof of tree transition from registry");
					}
				}
				(
					TreeUpdate::Remove { key } | TreeUpdate::RemoveIfPresent { key },
					TreeTransitionOperationResult::NotRemoved(proof),
				) => {
					if proof.verify(current.root_hash(), key).is_err()
						|| result.root.root_hash() != current.root_hash()
					{
						anyhow::bail!("failed to verify proof of tree transition from registry");
					}

					if matches!(update, TreeUpdate::Remove { .. }) {
						anyhow::bail!("the entry doesn't exist in the {} tree", T::NAME);
					}
				}
				_ => anyhow::bail!("registry returned an unexpected proof type"),
			}

			current = result.root;
		}

		Ok(current)
	}

	pub async fn blob_with_reporter(
		&self,
		hash: &Hash,
		reporter: Arc<dyn DownloadProgressReporter + 'static>,
	) -> anyhow::Result<bytes::Bytes> {
		let (_permit, response) = self
			.fetch(
				self.request(Method::GET, |api| match api {
					UnderstoodApiVersion::V2 => format!(
						"blob/by-hash/{}/{}",
						url_component_encode(&hash.algorithm().to_string()),
						url_component_encode(&hash.encoded()),
					),
				})
				.await?,
			)
			.await?;

		let reader = response_to_async_buf_read(response, reporter);
		let mut reader = std::pin::pin!(reader);

		let mut bytes = bytes::BytesMut::new();
		let mut hasher = hash.algorithm().hasher();

		loop {
			let buf = reader.fill_buf().await?;
			let n = buf.len();
			if n == 0 {
				break;
			}

			bytes.extend_from_slice(buf);
			hasher.update(buf);

			reader.consume(n);
		}

		let actual = hasher.finalize();
		anyhow::ensure!(
			actual == *hash,
			"blob hash mismatch: expected `{hash}`, got `{actual}`",
		);

		Ok(bytes.into())
	}

	pub async fn blob(&self, hash: &Hash) -> anyhow::Result<bytes::Bytes> {
		self.blob_with_reporter(hash, Arc::new(())).await
	}
}

async fn error_for_status_with_info(response: Response) -> anyhow::Result<Response> {
	if response.status().is_success() {
		return Ok(response);
	}

	let status = response.status();
	let url = response.url().clone();
	let body = response.bytes().await.unwrap_or_default();
	anyhow::bail!(
		"registry returned an error response for {url}: {} - {}",
		status,
		BString::from(&*body)
	)
}

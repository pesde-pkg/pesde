use std::collections::HashMap;
use std::collections::HashSet;

use actix_cors::Cors;
use actix_web::App;
use actix_web::HttpServer;
use actix_web::middleware::Compress;
use actix_web::middleware::NormalizePath;
use actix_web::middleware::TrailingSlash;
use actix_web::middleware::from_fn;
use actix_web::web;
use pesde::Url;
use pesde::registry::ApiConfig;
use pesde::registry::Scope;
use pesde::registry::ScopeId;
use pesde::signature::PublicKey;
use pesde::signature::PublicKeyAlgorithm;
use pesde::signature::SignatureKind;
use pesde_registry_core::db::Backend;
use rusty_s3::Bucket;
use rusty_s3::Credentials;
use rusty_s3::UrlStyle;
use tracing::level_filters::LevelFilter;
use tracing_actix_web::TracingLogger;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::shared::auth::TokenHash;
use crate::shared::auth::hash_token;
use crate::shared::blob::BlobStorage;
use crate::util::Env;

mod api;
mod shared;
mod util;

pub type Db = web::Data<dyn Backend>;

pub struct AppState {
	blob_storage: BlobStorage,
	allowed_pesde_registries: AllowedUrls,
	allowed_wally_indices: AllowedUrls,
	reserved_scopes: ReservedScopes,
	only_osi_approved_licenses: bool,
	require_licenses: bool,
	access_token_hash: Option<TokenHash>,
	read_requires_auth: bool,
	max_archive_size: usize,
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
	let tracing_env_filter = EnvFilter::builder()
		.with_default_directive(LevelFilter::INFO.into())
		.from_env_lossy();

	let fmt_layer = tracing_subscriber::fmt::layer();

	#[cfg(debug_assertions)]
	let fmt_layer = fmt_layer.with_timer(tracing_subscriber::fmt::time::uptime());

	#[cfg(not(debug_assertions))]
	let fmt_layer = fmt_layer.with_timer(tracing_subscriber::fmt::time::time());

	tracing_subscriber::registry()
		.with(tracing_env_filter)
		.with(fmt_layer)
		.init();

	let _ = dotenvy::dotenv();

	let address = Env::new("ADDRESS")
		.try_get()
		.await
		.unwrap_or_else(|| "0.0.0.0".to_string());
	let port = Env::new("PORT").try_parse().await.unwrap_or(8080);

	let max_archive_size: usize = Env::new("MAXIMUM_PACKAGE_ARCHIVE_SIZE")
		.try_parse()
		.await
		.unwrap_or(4 * 1024 * 1024);

	let api_config = ApiConfig {
		api_versions: api::VERSIONS,
		allowed_identities: [
			(PublicKeyAlgorithm::MlDsa87P384, [SignatureKind::Ssh].into()),
			(
				PublicKeyAlgorithm::MlDsa44Ed25519,
				[SignatureKind::Ssh].into(),
			),
		]
		.into(),
	};
	let api_config = web::Data::new(api_config);

	let db = shared::db::connect(&Env::new("DATABASE_URL").get().await)
		.await
		.map_err(std::io::Error::other)?;
	let db: Db = web::Data::from(db);

	let app_state = web::Data::new(AppState {
		blob_storage: 'blob: {
			if let Some(root) = Env::new("BLOB_STORAGE_ROOT").try_get().await {
				break 'blob BlobStorage::FS(
					root.parse()
						.expect("BLOB_STORAGE_ROOT must be a valid path"),
				);
			}

			if let Some(endpoint) = Env::new("S3_ENDPOINT").try_get().await {
				break 'blob BlobStorage::S3 {
					bucket: Bucket::new(
						endpoint.parse().expect("S3_ENDPOINT must be a valid URL"),
						UrlStyle::Path,
						Env::new("S3_BUCKET_NAME").get().await,
						Env::new("S3_REGION").get().await,
					)
					.unwrap(),
					credentials: Credentials::new(
						Env::new("S3_ACCESS_KEY").get().await,
						Env::new("S3_SECRET_KEY").get().await,
					),
					reqwest: reqwest::Client::builder()
						.user_agent(concat!(
							env!("CARGO_PKG_NAME"),
							"/",
							env!("CARGO_PKG_VERSION")
						))
						.build()
						.unwrap(),
				};
			}

			panic!("no blob storage backend configured; set BLOB_STORAGE_ROOT or S3_ENDPOINT");
		},
		reserved_scopes: ReservedScopes::from_env(Env::new("RESERVED_SCOPES")).await,
		allowed_pesde_registries: AllowedUrls::from_env(Env::new("ALLOWED_PESDE_REGISTRIES")).await,
		allowed_wally_indices: AllowedUrls::from_env(Env::new("ALLOWED_WALLY_INDICES")).await,
		only_osi_approved_licenses: Env::new("ONLY_OSI_APPROVED_LICENSES")
			.try_parse_bool()
			.await
			.unwrap_or(false),
		require_licenses: Env::new("REQUIRE_LICENSES")
			.try_parse_bool()
			.await
			.unwrap_or(false),
		access_token_hash: Env::new("ACCESS_TOKEN")
			.try_get()
			.await
			.as_deref()
			.map(hash_token),
		read_requires_auth: Env::new("READ_REQUIRES_AUTH")
			.try_parse_bool()
			.await
			.unwrap_or(false),
		max_archive_size,
	});

	HttpServer::new(move || {
		App::new()
			.app_data(app_state.clone())
			.app_data(db.clone())
			.app_data(api_config.clone())
			.wrap(NormalizePath::new(TrailingSlash::Trim))
			.wrap(Cors::permissive())
			.wrap(TracingLogger::default())
			.wrap(Compress::default())
			.wrap(from_fn(crate::shared::auth::authenticate))
			.route(
				"/",
				web::get()
					.to(async || concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"))),
			)
			.configure(api::api)
	})
	.bind((address, port))?
	.run()
	.await
}

pub struct AllowedUrls(Option<HashSet<Url>>);

impl AllowedUrls {
	pub async fn from_env(env: Env) -> Self {
		let Some(value) = env.try_get().await else {
			return Self(None);
		};

		let inner = match &*value {
			"*" => HashSet::new(),
			"" => panic!("allowed urls must be JSON array of URLs, or exactly `*`"),
			_ => serde_json::from_str(&value).expect("parsing allowed urls failed"),
		};

		Self(Some(inner))
	}

	#[must_use]
	pub fn allows(&self, url: &Url) -> bool {
		self.0
			.as_ref()
			.is_some_and(|a| a.is_empty() || a.contains(url))
	}
}

pub struct ReservedScopes(HashMap<ScopeId, HashSet<PublicKey>>);

impl ReservedScopes {
	pub async fn from_env(env: Env) -> Self {
		let Some(value) = env.try_get().await else {
			return Self(HashMap::new());
		};

		let inner: HashMap<Scope, HashSet<PublicKey>> =
			serde_json::from_str(&value).expect("parsing reserved scopes failed");
		let inner = inner
			.into_iter()
			.map(|(scope, keys)| (ScopeId::from(&scope), keys))
			.collect();

		Self(inner)
	}

	#[must_use]
	pub fn can_claim(&self, scope: &ScopeId, key: &PublicKey) -> bool {
		self.0.get(scope).is_none_or(|keys| keys.contains(key))
	}
}

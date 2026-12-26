use std::collections::HashMap;
use std::num::NonZero;
use std::sync::Arc;

use async_trait::async_trait;
use futures::lock::Mutex;
use futures::try_join;
use pesde::bounded::BoundedStr;
use pesde::hash::Blake3Hash;
use pesde::hash::Hash;
use pesde::jiff;
use pesde::registry::*;
use pesde::signature::PublicKey;
use pesde_registry_core::db::Backend;
use pesde_registry_core::db::CreatingScopeLockResult;
use pesde_registry_core::db::ExistingScopeLockResult;
use pesde_registry_core::db::GlobalWriteTransaction;
use pesde_registry_core::db::PermissionWidth;
use pesde_registry_core::db::ScopeWriteTransaction;
use sqlx::Database as _;
use sqlx::PgExecutor;
use sqlx::PgPool;
use sqlx::Postgres;
use sqlx::postgres::PgPoolOptions;
use sqlx::prelude::Type;
use sqlx::query;
use sqlx::query_scalar;

use crate::types::Pg;

mod contact;
mod label;
mod log;
mod scope;
mod types;
mod util;

pub const URL_SCHEMES: &[&str] = Postgres::URL_SCHEMES;

const BEGIN_WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";

pub async fn connect(url: &str) -> anyhow::Result<Arc<dyn Backend>> {
	let pool = PgPoolOptions::new().connect(url).await?;

	sqlx::migrate!().run(&pool).await?;

	let root = ScopeMembersTree::default().0;
	let members = query!(
		"INSERT INTO scope_members_node (blake3, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING",
		Pg(root) as _,
		TreeKind::Leaf as _,
	)
	.execute(&pool);

	let root = PackageVersionsTree::default().0;
	let versions = query!(
		"INSERT INTO versions_node (blake3, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING",
		Pg(root) as _,
		TreeKind::Leaf as _,
	)
	.execute(&pool);

	let root = PackageDeprecationsTree::default().0;
	let deprecations = query!(
		"INSERT INTO deprecations_node (blake3, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING",
		Pg(root) as _,
		TreeKind::Leaf as _,
	)
	.execute(&pool);

	try_join!(members, versions, deprecations)?;

	Ok(Arc::new(PostgresBackend { pool }))
}

#[derive(Debug, Clone, Copy, Type)]
#[sqlx(type_name = "tree_kind", rename_all = "snake_case")]
pub(crate) enum TreeKind {
	Internal,
	Leaf,
}

struct PostgresBackend {
	pool: PgPool,
}

struct PostgresTransaction {
	tx: Mutex<sqlx::PgTransaction<'static>>,
}

async fn check_permission(
	scope_id: &ScopeId,
	user: &PublicKey,
	permission_width: PermissionWidth<'_>,
	mut tx: impl AsExecutor,
) -> anyhow::Result<Option<ExistingScopeLockResult>> {
	let package = match permission_width {
		PermissionWidth::Package(name) => Some(Pg(*name.hash())),
		PermissionWidth::OnlySelf | PermissionWidth::Owner => None,
	};

	let record = query!(
		r#"
WITH RECURSIVE
head AS (
	SELECT scope_log_entry.owner, scope_log_entry.scope_members_root_blake3
	FROM global_log_scope_genesis_entry
	INNER JOIN scope_log_entry ON scope_log_entry.scope=global_log_scope_genesis_entry.idx
	WHERE global_log_scope_genesis_entry.name_blake3 = $1
	ORDER BY scope_log_entry.idx DESC
	LIMIT 1
),
members_tree (blake3) AS (
	SELECT head.scope_members_root_blake3
	FROM head
	UNION
	SELECT child.child_blake3
	FROM members_tree
	INNER JOIN scope_members_internal_node_child AS child ON child.node_blake3 = members_tree.blake3
)
SELECT
	EXISTS(SELECT 1 FROM global_log_scope_genesis_entry WHERE global_log_scope_genesis_entry.name_blake3 = $1) AS "scope_exists!",
	EXISTS(SELECT 1 FROM head WHERE head.owner = $2) AS "is_owner!",
	EXISTS(
		SELECT 1
		FROM members_tree
		INNER JOIN scope_members_leaf_node_entry AS entry ON entry.node_blake3 = members_tree.blake3
		WHERE entry.member = $2
	) AS "is_member!",
	EXISTS(
		SELECT 1
		FROM members_tree
		INNER JOIN scope_members_leaf_node_entry AS entry ON entry.node_blake3 = members_tree.blake3
		WHERE entry.member = $2 AND (
			NOT EXISTS(SELECT 1 FROM member_grant_package AS granted WHERE granted.grant_blake3 = entry.grant_blake3)
			OR EXISTS(SELECT 1 FROM member_grant_package AS granted WHERE granted.grant_blake3 = entry.grant_blake3 AND granted.local_name_blake3 = $3)
		)
	) AS "has_package!""#,
		Pg(*scope_id.hash()) as _,
		public_key_id(user) as _,
		package as _,
	)
	.fetch_one(tx.as_executor())
	.await?;

	if !record.scope_exists {
		return Ok(Some(ExistingScopeLockResult::DoesntExist));
	}

	let allowed = match permission_width {
		PermissionWidth::OnlySelf => record.is_owner || record.is_member,
		PermissionWidth::Package(_) => record.is_owner || record.has_package,
		PermissionWidth::Owner => record.is_owner,
	};

	if !allowed {
		return Ok(Some(ExistingScopeLockResult::Unauthorized));
	}

	Ok(None)
}

#[async_trait]
impl Backend for PostgresBackend {
	async fn begin_write_existing(
		&self,
		scope_id: &ScopeId,
		user: &PublicKey,
		permission_width: PermissionWidth<'_>,
	) -> anyhow::Result<ExistingScopeLockResult> {
		// query before locking to avoid letting arbitrary requests lock the log
		// this is not exploitable by race condition as this is rechecked after locking
		if let Some(ret) = check_permission(scope_id, user, permission_width, &self.pool).await? {
			return Ok(ret);
		}

		let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
		let scope_idx = query_scalar!(
			r"
SELECT idx
FROM global_log_scope_genesis_entry
WHERE name_blake3 = $1
FOR NO KEY UPDATE",
			Pg(*scope_id.hash()) as _
		)
		.fetch_one(&mut *tx)
		.await?;

		if let Some(ret) = check_permission(scope_id, user, permission_width, &mut tx).await? {
			return Ok(ret);
		}

		let head_idx = query_scalar!(
			r"
SELECT idx
FROM scope_log_entry
WHERE scope = $1
ORDER BY idx DESC
LIMIT 1",
			scope_idx
		)
		.fetch_one(&mut *tx)
		.await?;

		Ok(ExistingScopeLockResult::Ok {
			tx: Box::new(PostgresTransaction { tx: Mutex::new(tx) }),
			scope_size: NonZero::new(head_idx.cast_unsigned() + 1).unwrap(),
		})
	}

	async fn begin_write_creating(
		&self,
		scope_id: &ScopeId,
	) -> anyhow::Result<CreatingScopeLockResult> {
		// query before locking to avoid letting arbitrary requests lock the log
		// this is not exploitable by race condition as this is rechecked after locking
		async fn check(
			scope_id: &ScopeId,
			mut tx: impl AsExecutor,
		) -> anyhow::Result<Option<CreatingScopeLockResult>> {
			let exists = query_scalar!(
				r#"SELECT EXISTS(SELECT 1 FROM global_log_scope_genesis_entry WHERE name_blake3 = $1) AS "exists!""#,
				Pg(*scope_id.hash()) as _
			)
			.fetch_one(tx.as_executor())
			.await?;

			if exists {
				return Ok(Some(CreatingScopeLockResult::AlreadyExists));
			}

			Ok(None)
		}

		if let Some(ret) = check(scope_id, &self.pool).await? {
			return Ok(ret);
		}

		let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
		query_scalar!("SELECT id FROM global_log FOR UPDATE")
			.fetch_one(&mut *tx)
			.await?;

		if let Some(ret) = check(scope_id, &mut tx).await? {
			return Ok(ret);
		}

		let global_size = query_scalar!(
			r#"
SELECT idx + 1 AS "size!"
FROM global_log_scope_genesis_entry
ORDER BY idx DESC
LIMIT 1"#,
		)
		.fetch_optional(&mut *tx)
		.await?
		.map_or(0, i64::cast_unsigned);

		Ok(CreatingScopeLockResult::Ok {
			tx: Box::new(PostgresTransaction { tx: Mutex::new(tx) }),
			global_size,
		})
	}

	async fn is_key_locked(&self, key: &PublicKey) -> anyhow::Result<bool> {
		contact::is_key_locked(&self.pool, key).await
	}

	async fn key_email(&self, key: &PublicKey) -> anyhow::Result<Option<EmailResponse>> {
		contact::key_email(&self.pool, key).await
	}

	async fn request_email(
		&self,
		key: &PublicKey,
		email: &str,
		token: &str,
		signed_at: jiff::Timestamp,
	) -> anyhow::Result<bool> {
		contact::request_email(&self.pool, key, email, token, signed_at).await
	}

	async fn verify_email(&self, token: &str) -> anyhow::Result<bool> {
		contact::verify_email(&self.pool, token).await
	}

	async fn scope_labels(
		&self,
		scope_id: &ScopeId,
		viewer: &PublicKey,
	) -> anyhow::Result<Option<HashMap<PublicKey, BoundedStr<MAX_LABEL_LEN>>>> {
		if check_permission(scope_id, viewer, PermissionWidth::OnlySelf, &self.pool)
			.await?
			.is_some()
		{
			return Ok(None);
		}

		label::scope_labels(&self.pool, scope_id).await.map(Some)
	}
}

#[async_trait]
impl ScopeWriteTransaction for PostgresTransaction {
	async fn require_unlocked_key(&mut self, key: &PublicKey) -> anyhow::Result<bool> {
		contact::require_unlocked_key(self.tx.get_mut(), key).await
	}

	async fn lock_key(&mut self, key: &PublicKey) -> anyhow::Result<bool> {
		contact::lock_key(self.tx.get_mut(), key).await
	}

	async fn set_label(&mut self, request: &SetLabel) -> anyhow::Result<bool> {
		label::set_label(self.tx.get_mut(), request).await
	}

	async fn commit(self: Box<Self>) -> anyhow::Result<()> {
		self.tx.into_inner().commit().await.map_err(Into::into)
	}

	async fn rollback(self: Box<Self>) -> anyhow::Result<()> {
		self.tx.into_inner().rollback().await.map_err(Into::into)
	}
}

#[async_trait]
impl GlobalWriteTransaction for PostgresTransaction {
	fn into_scope_transaction(self: Box<Self>) -> Box<dyn ScopeWriteTransaction> {
		self
	}

	async fn rollback(self: Box<Self>) -> anyhow::Result<()> {
		self.tx.into_inner().rollback().await.map_err(Into::into)
	}
}

fn public_key_id(public_key: &PublicKey) -> Pg<CurrentHash> {
	Pg(Blake3Hash::digest(public_key.to_string()))
}

fn grant_id(grant: &ScopeGrant) -> Pg<CurrentHash> {
	let mut blake3 = Blake3Hash::hasher();
	for entry in grant.0.iter() {
		blake3.update(entry.pkg().hash().0.as_slice());
	}
	Pg(blake3.finalize())
}

impl PostgresTransaction {
	pub async fn insert_plaintexts(
		tx: &mut sqlx::PgTransaction<'_>,
		plaintexts: &[(Hash, Option<&str>)],
	) -> anyhow::Result<()> {
		let digests = plaintexts
			.iter()
			.map(|(hash, _)| hash.bytes())
			.collect::<Vec<_>>();
		let algorithms = plaintexts
			.iter()
			.map(|(hash, _)| Pg(hash.algorithm()))
			.collect::<Vec<_>>();
		let values = plaintexts
			.iter()
			.map(|&(_, value)| value)
			.collect::<Vec<_>>();

		query!(
			r"
INSERT INTO plaintext (digest, algorithm, value)
SELECT new.digest, new.algorithm, new.value
FROM UNNEST($1::BYTEA[], $2::hash_algorithm[], $3::TEXT[]) AS new (digest, algorithm, value)
ORDER BY new.digest, new.algorithm, new.value NULLS LAST
ON CONFLICT DO NOTHING",
			&digests as _,
			&algorithms as _,
			&values as _,
		)
		.execute(&mut **tx)
		.await?;

		Ok(())
	}

	pub async fn insert_public_key(
		tx: &mut sqlx::PgTransaction<'_>,
		public_key: &PublicKey,
	) -> anyhow::Result<Pg<CurrentHash>> {
		Self::insert_public_keys(tx, &[public_key]).await?;

		Ok(public_key_id(public_key))
	}

	pub async fn insert_public_keys(
		tx: &mut sqlx::PgTransaction<'_>,
		public_keys: &[&PublicKey],
	) -> anyhow::Result<Vec<Pg<CurrentHash>>> {
		let ids = public_keys
			.iter()
			.map(|key| public_key_id(key))
			.collect::<Vec<_>>();
		let algorithms = public_keys
			.iter()
			.map(|key| Pg(key.algorithm()))
			.collect::<Vec<_>>();
		let data = public_keys.iter().map(|key| key.data()).collect::<Vec<_>>();

		query!(
			r"
INSERT INTO public_key (id, algorithm, data)
SELECT new.id, new.algorithm, new.data
FROM UNNEST($1::BYTEA[], $2::public_key_algorithm[], $3::BYTEA[]) AS new (id, algorithm, data)
ORDER BY new.id
ON CONFLICT DO NOTHING",
			&ids as _,
			&algorithms as _,
			&data as _,
		)
		.execute(&mut **tx)
		.await?;

		Ok(ids)
	}

	pub async fn insert_grant(
		tx: &mut sqlx::PgTransaction<'_>,
		grant: &ScopeGrant,
	) -> anyhow::Result<Pg<CurrentHash>> {
		Self::insert_grants(tx, &[grant]).await?;

		Ok(grant_id(grant))
	}

	pub async fn insert_grants(
		tx: &mut sqlx::PgTransaction<'_>,
		grants: &[&ScopeGrant],
	) -> anyhow::Result<Vec<Pg<CurrentHash>>> {
		let ids = grants
			.iter()
			.map(|grant| grant_id(grant))
			.collect::<Vec<_>>();

		let plaintexts = grants
			.iter()
			.flat_map(|grant| grant.0.iter())
			.map(|entry| {
				(
					Hash::from(*entry.pkg().hash()),
					entry.plaintext().as_ref().map(LocalName::as_str),
				)
			})
			.collect::<Vec<_>>();
		Self::insert_plaintexts(tx, &plaintexts).await?;

		query!(
			r"
INSERT INTO member_grant (blake3)
SELECT new.blake3
FROM UNNEST($1::BYTEA[]) AS new (blake3)
ORDER BY new.blake3
ON CONFLICT DO NOTHING",
			&ids as _,
		)
		.execute(&mut **tx)
		.await?;

		let (grant_ids, packages): (Vec<_>, Vec<_>) = ids
			.iter()
			.zip(grants)
			.flat_map(|(&id, grant)| {
				grant
					.0
					.iter()
					.map(move |entry| (id, Pg(*entry.pkg().hash())))
			})
			.unzip();

		query!(
			r"
INSERT INTO member_grant_package (grant_blake3, local_name_blake3)
SELECT new.grant_blake3, new.local_name_blake3
FROM UNNEST($1::BYTEA[], $2::BYTEA[]) AS new (grant_blake3, local_name_blake3)
ORDER BY new.grant_blake3, new.local_name_blake3
ON CONFLICT DO NOTHING",
			&grant_ids as _,
			&packages as _,
		)
		.execute(&mut **tx)
		.await?;

		Ok(ids)
	}

	pub async fn insert_deprecation_reasons(
		tx: &mut sqlx::PgTransaction<'_>,
		reasons: &[&PackageDeprecationReason],
	) -> anyhow::Result<Vec<Hash>> {
		let plaintexts = reasons
			.iter()
			.map(|reason| {
				let value: &str = reason.plaintext();
				(*reason.hash(), (!value.is_empty()).then_some(value))
			})
			.collect::<Vec<_>>();
		Self::insert_plaintexts(tx, &plaintexts).await?;

		Ok(plaintexts.iter().map(|&(hash, _)| hash).collect())
	}
}

trait AsExecutor {
	fn as_executor(&mut self) -> impl PgExecutor<'_>;
}

impl AsExecutor for &PgPool {
	fn as_executor(&mut self) -> impl PgExecutor<'_> {
		&**self
	}
}

impl AsExecutor for &mut sqlx::PgTransaction<'_> {
	fn as_executor(&mut self) -> impl PgExecutor<'_> {
		&mut ***self
	}
}

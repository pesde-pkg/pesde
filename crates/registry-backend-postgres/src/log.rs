use anyhow::Context as _;
use async_trait::async_trait;
use pesde::hash::Hash;
use pesde::merkleberg::leaf_index_to_pos;
use pesde::registry::*;
use pesde::signature::PublicKey;
use pesde::signature::PublicKeyAlgorithm;
use pesde::signature::Signature;
use pesde::signature::SignatureKind;
use pesde_registry_core::features::global::GlobalReadRepository;
use pesde_registry_core::features::global::GlobalWriteRepository;
use sqlx::prelude::Type;
use sqlx::query;
use sqlx::query_scalar;

use crate::AsExecutor;
use crate::PostgresBackend;
use crate::PostgresTransaction;
use crate::types::Pg;
use crate::util::chrono_to_jiff;
use crate::util::jiff_to_chrono;

#[derive(Debug, Clone, Copy, Type)]
#[sqlx(type_name = "global_op_kind", rename_all = "snake_case")]
enum OpKind {
	ScopeGenesis,
}

async fn global_log_size(mut tx: impl AsExecutor) -> anyhow::Result<u64> {
	Ok(query_scalar!(
		r"
SELECT idx
FROM global_log_scope_genesis_entry
ORDER BY idx DESC
LIMIT 1",
	)
	.fetch_optional(tx.as_executor())
	.await?
	.map_or(0, |idx| idx.cast_unsigned() + 1))
}

async fn global_log_entry(
	mut tx: impl AsExecutor,
	index: u64,
) -> anyhow::Result<Option<GlobalEntry>> {
	let result = query!(
		r#"SELECT op_kind AS "op_kind: OpKind", published_at FROM global_log_entry WHERE idx = $1"#,
		index.cast_signed(),
	)
	.fetch_optional(tx.as_executor())
	.await?;

	let Some(record) = result else {
		return Ok(None);
	};

	let payload = match record.op_kind {
		OpKind::ScopeGenesis => GlobalEntryPayload::ScopeGenesis({
			let r = query!(
				r#"
SELECT
    global_log_scope_genesis_entry.sig_kind AS "sig_kind: Pg<SignatureKind>",
    global_log_scope_genesis_entry.sig,
    global_log_scope_genesis_entry.first_entry_hash AS "first_entry_hash: Pg<CurrentHash>",
    global_log_scope_genesis_entry.name_blake3 AS "name_blake3: Pg<CurrentHash>",
    public_key.algorithm AS "kind: Pg<PublicKeyAlgorithm>",
	public_key.data
FROM global_log_scope_genesis_entry
INNER JOIN public_key ON public_key.id=global_log_scope_genesis_entry.owner_id
WHERE global_log_scope_genesis_entry.idx = $1"#,
				index.cast_signed(),
			)
			.fetch_one(tx.as_executor())
			.await?;

			Signed::new(UnvalidatedSigned {
				sig: Signature::new(r.sig_kind.0, r.sig).context("corrupt signature")?,
				body: ScopeGenesisPayload {
					first_entry_hash: r.first_entry_hash.0,
					owner: PublicKey::new(r.kind.0, r.data).context("corrupt owner key")?,
					scope_id: ScopeId::new(r.name_blake3.0),
				},
			})?
		}),
	};

	Ok(Some(Entry {
		index,
		published_at: chrono_to_jiff(record.published_at)?,
		payload,
	}))
}

async fn global_log_node(mut tx: impl AsExecutor, pos: u64) -> anyhow::Result<Option<CurrentHash>> {
	let node = query_scalar!(
		r#"SELECT blake3 AS "blake3: Pg<CurrentHash>" FROM global_log_node WHERE pos = $1"#,
		pos.cast_signed(),
	)
	.fetch_optional(tx.as_executor())
	.await?;

	Ok(node.map(|node| node.0))
}

async fn global_log_nodes(
	mut tx: impl AsExecutor,
	positions: Vec<u64>,
) -> anyhow::Result<Vec<Option<CurrentHash>>> {
	let positions = positions
		.into_iter()
		.map(u64::cast_signed)
		.collect::<Vec<_>>();

	query_scalar!(
		r#"
SELECT node.blake3 AS "blake3: Pg<CurrentHash>"
FROM UNNEST($1::BIGINT[]) WITH ORDINALITY AS requested (pos, ord)
INNER JOIN global_log_node AS node ON node.pos=requested.pos
ORDER BY requested.ord"#,
		positions.as_slice(),
	)
	.fetch_all(tx.as_executor())
	.await?
	.into_iter()
	.map(|node| Ok(Some(node.0)))
	.collect()
}

#[async_trait]
impl GlobalReadRepository for PostgresBackend {
	async fn global_log_size(&self) -> anyhow::Result<u64> {
		global_log_size(&self.pool).await
	}

	async fn global_log_entry(&self, index: u64) -> anyhow::Result<Option<GlobalEntry>> {
		global_log_entry(&self.pool, index).await
	}

	async fn global_log_node(&self, pos: u64) -> anyhow::Result<Option<CurrentHash>> {
		global_log_node(&self.pool, pos).await
	}

	async fn global_log_nodes(
		&self,
		positions: Vec<u64>,
	) -> anyhow::Result<Vec<Option<CurrentHash>>> {
		global_log_nodes(&self.pool, positions).await
	}
}

#[async_trait]
impl GlobalReadRepository for PostgresTransaction {
	async fn global_log_size(&self) -> anyhow::Result<u64> {
		let mut tx = self.tx.lock().await;
		global_log_size(&mut *tx).await
	}

	async fn global_log_entry(&self, index: u64) -> anyhow::Result<Option<GlobalEntry>> {
		let mut tx = self.tx.lock().await;
		global_log_entry(&mut *tx, index).await
	}

	async fn global_log_node(&self, pos: u64) -> anyhow::Result<Option<CurrentHash>> {
		let mut tx = self.tx.lock().await;
		global_log_node(&mut *tx, pos).await
	}

	async fn global_log_nodes(
		&self,
		positions: Vec<u64>,
	) -> anyhow::Result<Vec<Option<CurrentHash>>> {
		let mut tx = self.tx.lock().await;
		global_log_nodes(&mut *tx, positions).await
	}
}

#[async_trait]
impl GlobalWriteRepository for PostgresTransaction {
	async fn append_global_log_nodes(
		&mut self,
		pos: u64,
		elems: Vec<CurrentHash>,
	) -> anyhow::Result<()> {
		let positions = (pos..)
			.take(elems.len())
			.map(u64::cast_signed)
			.collect::<Vec<_>>();
		let hashes = elems.into_iter().map(Pg).collect::<Vec<_>>();

		query!(
			"INSERT INTO global_log_node (pos, blake3) SELECT * FROM UNNEST($1::BIGINT[], $2::BYTEA[]) ON CONFLICT DO NOTHING",
			positions.as_slice(),
			&hashes as _,
		)
		.execute(&mut **self.tx.get_mut())
		.await?;

		Ok(())
	}

	async fn insert_scope_genesis(
		&mut self,
		scope: &Scope,
		entry: &Entry<Signed<ScopeGenesisPayload>>,
	) -> anyhow::Result<()> {
		let tx = self.tx.get_mut();
		let Entry {
			index,
			published_at,
			payload,
		} = entry;

		let published_at = jiff_to_chrono(*published_at)?;

		Self::insert_plaintexts(
			tx,
			&[(
				Hash::from(*payload.inner().body.scope_id.hash()),
				Some(scope.as_str()),
			)],
		)
		.await?;

		query!(
			"INSERT INTO global_log_entry (idx, pos, op_kind, published_at) VALUES ($1, $2, $3, $4)",
			index.cast_signed(),
			leaf_index_to_pos(*index).cast_signed(),
			OpKind::ScopeGenesis as _,
			published_at
		)
		.execute(&mut **tx)
		.await?;

		let UnvalidatedSigned {
			sig,
			body: ScopeGenesisPayload {
				scope_id,
				owner,
				first_entry_hash,
			},
		} = payload.inner();

		let owner_id = Self::insert_public_key(tx, owner).await?;

		query!(
			"INSERT INTO global_log_scope_genesis_entry (idx, sig_kind, sig, name_blake3, owner_id, first_entry_hash) VALUES ($1, $2, $3, $4, $5, $6)",
			index.cast_signed(),
			Pg(sig.kind()) as _,
			sig.data(),
			Pg(*scope_id.hash()) as _,
			owner_id as _,
			Pg(*first_entry_hash) as _,
		)
		.execute(&mut **tx)
		.await?;

		Ok(())
	}
}

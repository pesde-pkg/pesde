use std::collections::HashMap;

use anyhow::Context as _;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use pesde::bounded::BoundedStr;
use pesde::registry::*;
use pesde::signature::PublicKey;
use pesde::signature::PublicKeyAlgorithm;
use sqlx::PgPool;
use sqlx::PgTransaction;
use sqlx::query;

use crate::public_key_id;
use crate::types::Pg;
use crate::util::jiff_to_chrono;

pub(crate) async fn scope_labels(
	pool: &PgPool,
	scope_id: &ScopeId,
) -> anyhow::Result<HashMap<PublicKey, BoundedStr<MAX_LABEL_LEN>>> {
	query!(
		r#"
SELECT
	public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>",
	public_key.data,
	scope_label.label
FROM global_log_scope_genesis_entry AS genesis
INNER JOIN scope_label ON scope_label.scope = genesis.idx
INNER JOIN public_key ON public_key.id = scope_label.public_key_id
WHERE genesis.name_blake3 = $1 AND scope_label.label <> ''
"#,
		Pg(*scope_id.hash()) as _,
	)
	.fetch(pool)
	.map(|row| {
		let row = row?;

		anyhow::Ok((
			PublicKey::new(row.algorithm.0, row.data).context("corrupt public key")?,
			row.label.parse()?,
		))
	})
	.try_collect()
	.await
}

pub(crate) async fn set_label(
	tx: &mut PgTransaction<'_>,
	request: &SetLabel,
) -> anyhow::Result<bool> {
	let result = query!(
		r#"
INSERT INTO scope_label (scope, public_key_id, label, signed_at)
SELECT idx, $2::BYTEA, $3::TEXT, $4::TIMESTAMPTZ
FROM global_log_scope_genesis_entry
WHERE name_blake3 = $1
ON CONFLICT (scope, public_key_id) DO UPDATE SET label = EXCLUDED.label, signed_at = EXCLUDED.signed_at
WHERE scope_label.signed_at < EXCLUDED.signed_at
"#,
		Pg(*request.scope_id.hash()) as _,
		public_key_id(&request.key) as _,
		&request.label[..],
		jiff_to_chrono(request.requested_at)?,
	)
	.execute(&mut **tx)
	.await?;

	Ok(result.rows_affected() == 1)
}

pub(crate) async fn move_to_key(
	tx: &mut PgTransaction<'_>,
	scope_idx: i64,
	old_key: Pg<CurrentHash>,
	new_key: Pg<CurrentHash>,
) -> anyhow::Result<()> {
	query!(
		"UPDATE scope_label SET public_key_id = $3 WHERE scope = $1 AND public_key_id = $2",
		scope_idx,
		old_key as _,
		new_key as _,
	)
	.execute(&mut **tx)
	.await?;

	Ok(())
}

pub(crate) async fn remove(
	tx: &mut PgTransaction<'_>,
	scope_idx: i64,
	key: Pg<CurrentHash>,
) -> anyhow::Result<()> {
	query!(
		"DELETE FROM scope_label WHERE scope = $1 AND public_key_id = $2",
		scope_idx,
		key as _,
	)
	.execute(&mut **tx)
	.await?;

	Ok(())
}

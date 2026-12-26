use pesde::jiff;
use pesde::registry::*;
use pesde::signature::PublicKey;
use sqlx::PgPool;
use sqlx::PgTransaction;
use sqlx::query;
use sqlx::query_scalar;

use crate::PostgresTransaction;
use crate::public_key_id;
use crate::types::Pg;
use crate::util::jiff_to_chrono;

pub(crate) async fn is_key_locked(pool: &PgPool, key: &PublicKey) -> anyhow::Result<bool> {
	let locked = query_scalar!(
		"SELECT locked FROM public_key WHERE id = $1",
		public_key_id(key) as _,
	)
	.fetch_optional(pool)
	.await?;

	Ok(locked == Some(true))
}

pub(crate) async fn require_unlocked_key(
	tx: &mut PgTransaction<'_>,
	key: &PublicKey,
) -> anyhow::Result<bool> {
	let id = PostgresTransaction::insert_public_key(tx, key).await?;
	let locked = query_scalar!(
		"SELECT locked FROM public_key WHERE id = $1 FOR SHARE",
		id as _,
	)
	.fetch_one(&mut **tx)
	.await?;

	Ok(!locked)
}

pub(crate) async fn lock_key(tx: &mut PgTransaction<'_>, key: &PublicKey) -> anyhow::Result<bool> {
	query!(
		"SELECT locked FROM public_key WHERE id = $1 FOR NO KEY UPDATE",
		public_key_id(key) as _,
	)
	.fetch_one(&mut **tx)
	.await?;

	let used = query_scalar!(
		r#"
WITH RECURSIVE
tip AS (
	SELECT head.owner, head.scope_members_root_blake3
	FROM global_log_scope_genesis_entry AS genesis
	CROSS JOIN LATERAL (
		SELECT owner, scope_members_root_blake3
		FROM scope_log_entry
		WHERE scope_log_entry.scope = genesis.idx
		ORDER BY idx DESC
		LIMIT 1
	) AS head
),
members_tree (blake3) AS (
	SELECT scope_members_root_blake3 FROM tip
	UNION
	SELECT child.child_blake3
	FROM members_tree
	INNER JOIN scope_members_internal_node_child AS child ON child.node_blake3 = members_tree.blake3
)
SELECT (
	EXISTS(SELECT 1 FROM tip WHERE owner = $1)
	OR EXISTS(
		SELECT 1
		FROM members_tree
		INNER JOIN scope_members_leaf_node_entry AS entry ON entry.node_blake3 = members_tree.blake3
		WHERE entry.member = $1
	)
) AS "used!"
"#,
		public_key_id(key) as _,
	)
	.fetch_one(&mut **tx)
	.await?;

	if used {
		return Ok(false);
	}

	query!(
		r#"
WITH orphaned AS (
	DELETE FROM contact
	WHERE id = (SELECT contact_id FROM public_key WHERE id = $1)
		AND NOT EXISTS(SELECT 1 FROM public_key WHERE contact_id = contact.id AND id <> $1)
)
UPDATE public_key SET locked = TRUE, contact_id = NULL WHERE id = $1
"#,
		public_key_id(key) as _,
	)
	.execute(&mut **tx)
	.await?;

	Ok(true)
}

pub(crate) async fn share_contact(
	tx: &mut PgTransaction<'_>,
	old_key: Pg<CurrentHash>,
	new_key: Pg<CurrentHash>,
) -> anyhow::Result<()> {
	query!(
		r#"
WITH
created AS (
	INSERT INTO contact (email)
	SELECT '' FROM public_key WHERE id = $1 AND contact_id IS NULL
	RETURNING id
),
shared AS (
	SELECT contact_id AS id FROM public_key WHERE id = $1 AND contact_id IS NOT NULL
	UNION ALL
	SELECT id FROM created
)
UPDATE public_key SET contact_id = shared.id
FROM shared
WHERE public_key.id IN ($1, $2) AND public_key.contact_id IS NULL
"#,
		old_key as _,
		new_key as _,
	)
	.execute(&mut **tx)
	.await?;

	Ok(())
}

pub(crate) async fn key_email(
	pool: &PgPool,
	key: &PublicKey,
) -> anyhow::Result<Option<EmailResponse>> {
	let row = query!(
		r#"
SELECT
	COALESCE(contact.email, '') AS "email!: Box<str>",
	COALESCE(contact.pending_email, '') AS "pending_email!: Box<str>"
FROM public_key
LEFT JOIN contact ON contact.id=public_key.contact_id
WHERE public_key.id = $1"#,
		public_key_id(key) as _,
	)
	.fetch_optional(pool)
	.await?;

	Ok(row.map(|row| EmailResponse {
		email: row.email,
		pending_email: row.pending_email,
	}))
}

pub(crate) async fn request_email(
	pool: &PgPool,
	key: &PublicKey,
	email: &str,
	token: &str,
	signed_at: jiff::Timestamp,
) -> anyhow::Result<bool> {
	let id = query_scalar!(
		r#"
WITH
key AS (
	SELECT contact_id FROM public_key WHERE id = $1 AND NOT locked FOR NO KEY UPDATE
),
upserted AS (
	INSERT INTO contact (id, signed_at, pending_email, email_token)
	OVERRIDING SYSTEM VALUE
	SELECT
		COALESCE(contact_id, nextval(pg_get_serial_sequence('contact', 'id'))),
		$2,
		$3::TEXT,
		$4::TEXT
	FROM key
	ON CONFLICT (id) DO UPDATE SET
		signed_at = EXCLUDED.signed_at,
		email = CASE WHEN EXCLUDED.pending_email = '' THEN '' ELSE contact.email END,
		pending_email = EXCLUDED.pending_email,
		email_token = EXCLUDED.email_token
	WHERE contact.signed_at IS NULL OR contact.signed_at < EXCLUDED.signed_at
	RETURNING id
),
linked AS (
	UPDATE public_key SET contact_id = upserted.id
	FROM upserted
	WHERE public_key.id = $1 AND public_key.contact_id IS NULL
)
SELECT id AS "id!" FROM upserted
"#,
		public_key_id(key) as _,
		jiff_to_chrono(signed_at)?,
		email,
		token,
	)
	.fetch_optional(pool)
	.await?;

	Ok(id.is_some())
}

pub(crate) async fn verify_email(pool: &PgPool, token: &str) -> anyhow::Result<bool> {
	let result = query!(
		r#"
UPDATE contact
SET email = pending_email, pending_email = '', email_token = ''
WHERE email_token = $1 AND email_token <> ''
"#,
		token,
	)
	.execute(pool)
	.await?;

	Ok(result.rows_affected() == 1)
}

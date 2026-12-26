use std::collections::BTreeSet;
use std::num::NonZero;
use std::sync::Arc;

use anyhow::Context as _;
use async_trait::async_trait;
use pesde::bounded::BoundedBTreeSet;
use pesde::bounded::BoundedStr;
use pesde::hash::Hash;
use pesde::hash::HashAlgorithm;
use pesde::merkle_bplustree::HasherOutput;
use pesde::merkle_bplustree::node::TreeInternalNode;
use pesde::merkle_bplustree::node::TreeLeafNode;
use pesde::merkle_bplustree::node::TreeNode;
use pesde::merkleberg::leaf_index_to_pos;
use pesde::registry::*;
use pesde::signature::PublicKey;
use pesde::signature::PublicKeyAlgorithm;
use pesde::signature::Signature;
use pesde::signature::SignatureKind;
use pesde_registry_core::features::scope::ScopeReadRepository;
use pesde_registry_core::features::scope::ScopeTreeReadRepository;
use pesde_registry_core::features::scope::ScopeTreeWriteRepository;
use pesde_registry_core::features::scope::ScopeWriteRepository;
use sqlx::prelude::Type;
use sqlx::query;
use sqlx::query_scalar;

use crate::AsExecutor;
use crate::PostgresBackend;
use crate::PostgresTransaction;
use crate::TreeKind;
use crate::contact;
use crate::label;
use crate::types::Pg;
use crate::util::chrono_to_jiff;
use crate::util::jiff_to_chrono;

#[derive(Debug, Clone, Copy, Type)]
#[sqlx(type_name = "scope_namespace", rename_all = "snake_case")]
enum ScopeNamespace {
	Signed,
	Admin,
}

#[derive(Debug, Clone, Copy, Type)]
#[sqlx(type_name = "signed_op_kind", rename_all = "snake_case")]
enum SignedOpKind {
	AddMember,
	UpdateMemberGrant,
	RotateKey,
	RemoveMember,
	TransferOwnership,
	PublishVersion,
	SetYanked,
	SetDeprecation,
}

#[derive(Debug, Clone, Copy, Type)]
#[sqlx(type_name = "admin_op_kind", rename_all = "snake_case")]
enum AdminOpKind {
	TransferOwnership,
	SetYanked,
}

async fn scope_log_size(
	mut tx: impl AsExecutor,
	scope_id: &ScopeId,
) -> anyhow::Result<Option<NonZero<u64>>> {
	let size = query_scalar!(
		r#"
SELECT scope_log_entry.idx + 1 AS "size!"
FROM scope_log_entry
INNER JOIN global_log_scope_genesis_entry ON global_log_scope_genesis_entry.idx=scope_log_entry.scope
WHERE global_log_scope_genesis_entry.name_blake3 = $1
ORDER BY scope_log_entry.idx DESC
LIMIT 1"#,
		Pg(*scope_id.hash()) as _
	)
	.fetch_optional(tx.as_executor())
	.await?;

	Ok(size.and_then(|size| NonZero::new(size.cast_unsigned())))
}

async fn scope_grants(
	tx: &mut impl AsExecutor,
	ids: &[Pg<CurrentHash>],
) -> anyhow::Result<Vec<ScopeGrant>> {
	let rows = query!(
		r#"
SELECT requested.ord AS "ord!", member_grant_package.local_name_blake3 AS "package?: Pg<CurrentHash>", plaintext.value AS "plaintext?"
FROM UNNEST($1::BYTEA[]) WITH ORDINALITY AS requested (blake3, ord)
INNER JOIN member_grant ON member_grant.blake3=requested.blake3
LEFT JOIN member_grant_package ON member_grant_package.grant_blake3=member_grant.blake3
LEFT JOIN plaintext ON plaintext.digest=member_grant_package.local_name_blake3 AND plaintext.algorithm=member_grant_package.local_name_algorithm
ORDER BY requested.ord, member_grant_package.local_name_blake3"#,
		ids as _,
	)
	.fetch_all(tx.as_executor())
	.await?;

	let mut grants = vec![None::<BTreeSet<ScopeGrantEntry>>; ids.len()];

	for r in rows {
		let grant = grants
			.get_mut(usize::try_from(r.ord - 1)?)
			.context("grant ordinal out of range")?
			.get_or_insert_default();

		if let Some(package) = r.package {
			let plaintext = r
				.plaintext
				.map(|plaintext| plaintext.parse::<LocalName>())
				.transpose()?;

			grant.insert(ScopeGrantEntry::new(
				LocalNameId::new(package.0),
				plaintext,
			)?);
		}
	}

	grants
		.into_iter()
		.map(|grant| {
			let grant = grant.context("missing member grant")?;
			anyhow::Ok(ScopeGrant(BoundedBTreeSet::new(grant)?))
		})
		.collect()
}

async fn scope_grant(tx: &mut impl AsExecutor, id: Pg<CurrentHash>) -> anyhow::Result<ScopeGrant> {
	scope_grants(tx, &[id])
		.await?
		.pop()
		.context("missing member grant")
}

async fn scope_log_entry(
	mut tx: impl AsExecutor,
	scope_id: ScopeId,
	index: u64,
) -> anyhow::Result<Option<ScopeEntry>> {
	let result = query!(
		r#"
SELECT
	scope_log_entry.scope AS scope_idx,
	ns AS "ns: ScopeNamespace",
	published_at,
	public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>",
	public_key.data,
	scope_members_root_blake3 AS "scope_members_root: Pg<CurrentHash>",
	versions_root_blake3 AS "versions_root: Pg<CurrentHash>",
	deprecations_root_blake3 AS "deprecations_root: Pg<CurrentHash>",
	(
		SELECT previous.blake3
		FROM scope_log_entry AS previous_entry
		INNER JOIN scope_log_node AS previous ON previous.scope=previous_entry.scope AND previous.pos=previous_entry.pos
		WHERE previous_entry.scope = scope_log_entry.scope AND previous_entry.idx = $1
	) AS "prev_hash?: Pg<CurrentHash>"
FROM scope_log_entry
INNER JOIN global_log_scope_genesis_entry ON global_log_scope_genesis_entry.idx=scope_log_entry.scope
INNER JOIN public_key ON public_key.id=scope_log_entry.owner
WHERE global_log_scope_genesis_entry.name_blake3 = $2 AND scope_log_entry.idx = $3"#,
		index.checked_sub(1).map(u64::cast_signed),
		Pg(*scope_id.hash()) as _,
		index.cast_signed(),
	)
	.fetch_optional(tx.as_executor())
	.await?;

	let Some(record) = result else {
		return Ok(None);
	};

	let header = ScopeOpHeader {
		scope_id,
		prev_hash: match record.prev_hash {
			Some(hash) => hash.0,
			None => CurrentHash::new([0u8; 32]).context("corrupt prev_hash")?,
		},
		post_state: ScopeState {
			owner: PublicKey::new(record.algorithm.0, record.data).context("corrupt owner key")?,
			scope_members_root: ScopeMembersTree(record.scope_members_root.0),
			package_versions_root: PackageVersionsTree(record.versions_root.0),
			package_deprecations_root: PackageDeprecationsTree(record.deprecations_root.0),
		},
	};

	let payload = match record.ns {
		ScopeNamespace::Signed => ScopeEntryPayload::User({
			let signed_record = query!(
				r#"
SELECT
	signed_scope_log_entry.op_kind AS "op_kind: SignedOpKind",
	signed_scope_log_entry.sig_kind AS "sig_kind: Pg<SignatureKind>",
	signed_scope_log_entry.sig,
	public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>",
	public_key.data
FROM signed_scope_log_entry
INNER JOIN public_key ON public_key.id=signed_scope_log_entry.signer
WHERE signed_scope_log_entry.scope = $1 AND signed_scope_log_entry.idx = $2"#,
				record.scope_idx,
				index.cast_signed(),
			)
			.fetch_one(tx.as_executor())
			.await?;

			let header = UserScopeOpHeader {
				common: header,
				signer: PublicKey::new(signed_record.algorithm.0, signed_record.data)
					.context("corrupt signer")?,
			};

			let body = match signed_record.op_kind {
				SignedOpKind::AddMember => {
					let r = query!(
						r#"
SELECT
	signed_add_member_scope_log_entry.consent_kind AS "consent_kind: Pg<SignatureKind>",
	signed_add_member_scope_log_entry.consent,
	signed_add_member_scope_log_entry.nonce,
	signed_add_member_scope_log_entry.grant_blake3 AS "grant_blake3: Pg<CurrentHash>",
	public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>",
	public_key.data
FROM signed_add_member_scope_log_entry
INNER JOIN public_key ON public_key.id=signed_add_member_scope_log_entry.member
WHERE signed_add_member_scope_log_entry.scope = $1 AND signed_add_member_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					let member = UnvalidatedSigned {
						sig: Signature::new(r.consent_kind.0, r.consent),
						body: UnvalidatedConsent {
							nonce: r.nonce.try_into().ok().context("corrupt nonce")?,
							consenter: PublicKey::new(r.algorithm.0, r.data)
								.context("corrupt scope member")?,
						},
					};

					let grant = scope_grant(&mut tx, r.grant_blake3).await?;

					UserScopeOp::AddMember(AddMemberUserScopeOpBody::new(header, member, grant)?)
				}
				SignedOpKind::UpdateMemberGrant => {
					let r = query!(
						r#"
SELECT
	signed_update_member_grant_scope_log_entry.grant_blake3 AS "grant_blake3: Pg<CurrentHash>",
	public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>",
	public_key.data
FROM signed_update_member_grant_scope_log_entry
INNER JOIN public_key ON public_key.id=signed_update_member_grant_scope_log_entry.member
WHERE signed_update_member_grant_scope_log_entry.scope = $1 AND signed_update_member_grant_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					UserScopeOp::UpdateMemberGrant(UpdateMemberGrantUserScopeOpBody {
						header,
						member: ScopeMember(
							PublicKey::new(r.algorithm.0, r.data)
								.context("corrupt scope member")?,
						),
						grant: scope_grant(&mut tx, r.grant_blake3).await?,
					})
				}
				SignedOpKind::RotateKey => {
					let r = query!(
						r#"
SELECT
	signed_rotate_key_scope_log_entry.consent_kind AS "consent_kind: Pg<SignatureKind>",
	signed_rotate_key_scope_log_entry.consent,
	signed_rotate_key_scope_log_entry.nonce,
	public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>",
	public_key.data
FROM signed_rotate_key_scope_log_entry
INNER JOIN public_key ON public_key.id=signed_rotate_key_scope_log_entry.new_key
WHERE signed_rotate_key_scope_log_entry.scope = $1 AND signed_rotate_key_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					let new_key = UnvalidatedSigned {
						sig: Signature::new(r.consent_kind.0, r.consent),
						body: UnvalidatedConsent {
							nonce: r.nonce.try_into().ok().context("corrupt nonce")?,
							consenter: PublicKey::new(r.algorithm.0, r.data)
								.context("corrupt new key")?,
						},
					};

					UserScopeOp::RotateKey(RotateKeyUserScopeOpBody::new(header, new_key)?)
				}
				SignedOpKind::RemoveMember => {
					let r = query!(
						r#"
SELECT
	public_key.algorithm AS "algorithm?: Pg<PublicKeyAlgorithm>",
	public_key.data AS "data?"
FROM signed_remove_member_scope_log_entry
LEFT JOIN public_key ON public_key.id=signed_remove_member_scope_log_entry.member
WHERE signed_remove_member_scope_log_entry.scope = $1 AND signed_remove_member_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					let member = r
						.algorithm
						.zip(r.data)
						.map(|(kind, data)| {
							PublicKey::new(kind.0, data)
								.context("corrupt removed member")
								.map(ScopeMember)
						})
						.transpose()?;

					UserScopeOp::RemoveMember(RemoveMemberUserScopeOpBody { header, member })
				}
				SignedOpKind::TransferOwnership => {
					let r = query!(
						r#"
SELECT
	signed_transfer_ownership_scope_log_entry.consent_kind AS "consent_kind: Pg<SignatureKind>",
	signed_transfer_ownership_scope_log_entry.consent,
	signed_transfer_ownership_scope_log_entry.nonce,
	public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>",
	public_key.data
FROM signed_transfer_ownership_scope_log_entry
INNER JOIN scope_log_entry ON scope_log_entry.scope=signed_transfer_ownership_scope_log_entry.scope AND scope_log_entry.idx=signed_transfer_ownership_scope_log_entry.idx
INNER JOIN public_key ON public_key.id=scope_log_entry.owner
WHERE signed_transfer_ownership_scope_log_entry.scope = $1 AND signed_transfer_ownership_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					let new_owner = UnvalidatedSigned {
						sig: Signature::new(r.consent_kind.0, r.consent),
						body: UnvalidatedConsent {
							nonce: r.nonce.try_into().ok().context("corrupt nonce")?,
							consenter: PublicKey::new(r.algorithm.0, r.data)
								.context("corrupt new owner")?,
						},
					};

					UserScopeOp::TransferOwnership(TransferOwnershipUserScopeOpBody::new(
						header, new_owner,
					)?)
				}
				SignedOpKind::PublishVersion => {
					let r = query!(
						r#"
SELECT package.local_name_blake3 AS "local_name_blake3: Pg<CurrentHash>", package_version.version, package_version.archive_algorithm AS "archive_algorithm: Pg<HashAlgorithm>", package_version.archive_digest, package_version.manifest_algorithm AS "manifest_algorithm: Pg<HashAlgorithm>", package_version.manifest_digest
FROM signed_publish_version_scope_log_entry
INNER JOIN package_version ON package_version.scope=signed_publish_version_scope_log_entry.scope AND package_version.idx=signed_publish_version_scope_log_entry.idx
INNER JOIN package ON package.scope=package_version.scope AND package.idx=package_version.package_idx
WHERE signed_publish_version_scope_log_entry.scope = $1 AND signed_publish_version_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					UserScopeOp::PublishVersion(PublishVersionUserScopeOpBody {
						header,
						package_version: PackageVersion {
							pkg: LocalNameId::new(r.local_name_blake3.0),
							version: r.version.parse()?,
						},
						archive_hash: Hash::new(r.archive_algorithm.0, r.archive_digest)?,
						manifest_hash: Hash::new(r.manifest_algorithm.0, r.manifest_digest)?,
					})
				}
				SignedOpKind::SetYanked => {
					let r = query!(
						r#"
SELECT package.local_name_blake3 AS "local_name_blake3: Pg<CurrentHash>", package_version.version, signed_set_yanked_scope_log_entry.yanked AS "yanked: bool"
FROM signed_set_yanked_scope_log_entry
INNER JOIN package_version ON package_version.scope=signed_set_yanked_scope_log_entry.scope AND package_version.idx=signed_set_yanked_scope_log_entry.version_idx
INNER JOIN package ON package.scope=package_version.scope AND package.idx=package_version.package_idx
WHERE signed_set_yanked_scope_log_entry.scope = $1 AND signed_set_yanked_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					UserScopeOp::SetYanked(SetYankedUserScopeOpBody {
						header,
						package_version: PackageVersion {
							pkg: LocalNameId::new(r.local_name_blake3.0),
							version: r.version.parse()?,
						},
						yanked: r.yanked,
					})
				}
				SignedOpKind::SetDeprecation => {
					let r = query!(
						r#"
SELECT package.local_name_blake3 AS "local_name_blake3: Pg<CurrentHash>", signed_set_deprecation_scope_log_entry.reason_algorithm AS "reason_algorithm: Pg<HashAlgorithm>", signed_set_deprecation_scope_log_entry.reason_digest, plaintext.value AS "plaintext?"
FROM signed_set_deprecation_scope_log_entry
INNER JOIN package ON package.scope=signed_set_deprecation_scope_log_entry.scope AND package.idx=signed_set_deprecation_scope_log_entry.package_idx
LEFT JOIN plaintext ON plaintext.digest=signed_set_deprecation_scope_log_entry.reason_digest AND plaintext.algorithm=signed_set_deprecation_scope_log_entry.reason_algorithm
WHERE signed_set_deprecation_scope_log_entry.scope = $1 AND signed_set_deprecation_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					let state = r
						.reason_algorithm
						.zip(r.reason_digest)
						.map(|(algorithm, digest)| {
							anyhow::Ok(PackageDeprecationValue {
								reason: PackageDeprecationReason::new(
									Hash::new(algorithm.0, digest)?,
									BoundedStr::new(r.plaintext.unwrap_or_default())?,
								)?,
							})
						})
						.transpose()?;

					UserScopeOp::SetDeprecation(SetDeprecationUserScopeOpBody {
						header,
						pkg: LocalNameId::new(r.local_name_blake3.0),
						state,
					})
				}
			};

			Signed::new(UnvalidatedSigned {
				sig: Signature::new(signed_record.sig_kind.0, signed_record.sig),
				body,
			})?
		}),
		ScopeNamespace::Admin => ScopeEntryPayload::Admin({
			let op_kind = query_scalar!(
				r#"
SELECT op_kind AS "op_kind: AdminOpKind"
FROM admin_scope_log_entry
WHERE scope = $1 AND idx = $2"#,
				record.scope_idx,
				index.cast_signed(),
			)
			.fetch_one(tx.as_executor())
			.await?;

			match op_kind {
				AdminOpKind::TransferOwnership => {
					let r = query!(
						r#"
SELECT public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>", public_key.data
FROM admin_transfer_ownership_scope_log_entry
INNER JOIN public_key ON public_key.id=admin_transfer_ownership_scope_log_entry.new_owner
WHERE admin_transfer_ownership_scope_log_entry.scope = $1 AND admin_transfer_ownership_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					AdminScopeOp::TransferOwnership(TransferOwnershipAdminScopeOpBody {
						header,
						new_owner: PublicKey::new(r.algorithm.0, r.data)
							.context("corrupt new owner")?,
					})
				}
				AdminOpKind::SetYanked => {
					let r = query!(
						r#"
SELECT package.local_name_blake3 AS "local_name_blake3: Pg<CurrentHash>", package_version.version, admin_set_yanked_scope_log_entry.yanked AS "yanked: bool"
FROM admin_set_yanked_scope_log_entry
INNER JOIN package_version ON package_version.scope=admin_set_yanked_scope_log_entry.scope AND package_version.idx=admin_set_yanked_scope_log_entry.version_idx
INNER JOIN package ON package.scope=package_version.scope AND package.idx=package_version.package_idx
WHERE admin_set_yanked_scope_log_entry.scope = $1 AND admin_set_yanked_scope_log_entry.idx = $2"#,
						record.scope_idx,
						index.cast_signed(),
					)
					.fetch_one(tx.as_executor())
					.await?;

					AdminScopeOp::SetYanked(SetYankedAdminScopeOpBody {
						header,
						pkg: LocalNameId::new(r.local_name_blake3.0),
						version: r.version.parse()?,
						yanked: r.yanked,
					})
				}
			}
		}),
	};

	Ok(Some(Entry {
		index,
		published_at: chrono_to_jiff(record.published_at)?,
		payload,
	}))
}

async fn scope_log_node(
	mut tx: impl AsExecutor,
	scope_id: &ScopeId,
	pos: u64,
) -> anyhow::Result<Option<CurrentHash>> {
	let node = query_scalar!(
		r#"
SELECT scope_log_node.blake3 AS "blake3: Pg<CurrentHash>"
FROM scope_log_node
INNER JOIN global_log_scope_genesis_entry ON global_log_scope_genesis_entry.idx=scope_log_node.scope
WHERE global_log_scope_genesis_entry.name_blake3 = $1 AND scope_log_node.pos = $2"#,
		Pg(*scope_id.hash()) as _,
		pos.cast_signed(),
	)
	.fetch_optional(tx.as_executor())
	.await?;

	Ok(node.map(|node| node.0))
}

async fn scope_log_nodes(
	mut tx: impl AsExecutor,
	scope_id: &ScopeId,
	positions: Vec<u64>,
) -> anyhow::Result<Vec<Option<CurrentHash>>> {
	let positions = positions
		.into_iter()
		.map(u64::cast_signed)
		.collect::<Vec<_>>();

	query_scalar!(
		r#"
SELECT node.blake3 AS "blake3: Pg<CurrentHash>"
FROM UNNEST($2::BIGINT[]) WITH ORDINALITY AS requested (pos, ord)
INNER JOIN global_log_scope_genesis_entry AS genesis ON genesis.name_blake3 = $1
INNER JOIN scope_log_node AS node ON node.scope=genesis.idx AND node.pos=requested.pos
ORDER BY requested.ord"#,
		Pg(*scope_id.hash()) as _,
		positions.as_slice(),
	)
	.fetch_all(tx.as_executor())
	.await?
	.into_iter()
	.map(|node| Ok(Some(node.0)))
	.collect()
}

async fn scope_members_node(
	mut tx: impl AsExecutor,
	hash: &CurrentHash,
) -> anyhow::Result<Option<TreeNode<ScopeMembersTree>>> {
	let Some(kind) = query_scalar!(
		r#"SELECT kind AS "kind: TreeKind" FROM scope_members_node WHERE blake3 = $1"#,
		Pg(*hash) as _,
	)
	.fetch_optional(tx.as_executor())
	.await?
	else {
		return Ok(None);
	};

	let node = match kind {
		TreeKind::Internal => {
			let keys = query!(
				r#"
SELECT public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>", public_key.data
FROM scope_members_internal_node_key AS key
INNER JOIN public_key ON public_key.id=key.member
WHERE key.node_blake3 = $1
ORDER BY key.idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?
			.into_iter()
			.map(|r| {
				PublicKey::new(r.algorithm.0, r.data)
					.context("corrupt public key")
					.map(ScopeMember)
			})
			.collect::<anyhow::Result<_>>()?;

			let children = query_scalar!(
				r#"
SELECT child_blake3 AS "child_blake3: Pg<CurrentHash>"
FROM scope_members_internal_node_child
WHERE node_blake3 = $1
ORDER BY idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?
			.into_iter()
			.map(|child| child.0)
			.collect();

			let node =
				TreeInternalNode::new(keys, children).context("tree internal node is illegal")?;
			TreeNode::Internal(Arc::new(node))
		}
		TreeKind::Leaf => {
			let rows = query!(
				r#"
SELECT public_key.algorithm AS "algorithm: Pg<PublicKeyAlgorithm>", public_key.data, entry.grant_blake3 AS "grant_blake3: Pg<CurrentHash>"
FROM scope_members_leaf_node_entry AS entry
INNER JOIN public_key ON public_key.id=entry.member
WHERE entry.node_blake3 = $1
ORDER BY entry.idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?;

			let grant_ids = rows.iter().map(|r| r.grant_blake3).collect::<Vec<_>>();
			let values = scope_grants(&mut tx, &grant_ids)
				.await?
				.into_iter()
				.map(|grant| ScopeMemberValue { grant })
				.collect();
			let keys = rows
				.into_iter()
				.map(|r| {
					PublicKey::new(r.algorithm.0, r.data)
						.context("corrupt public key")
						.map(ScopeMember)
				})
				.collect::<anyhow::Result<_>>()?;

			let node = TreeLeafNode::new(keys, values).context("tree leaf node is illegal")?;
			TreeNode::Leaf(Arc::new(node))
		}
	};

	Ok(Some(node))
}

async fn package_versions_node(
	mut tx: impl AsExecutor,
	hash: &CurrentHash,
) -> anyhow::Result<Option<TreeNode<PackageVersionsTree>>> {
	let Some(kind) = query_scalar!(
		r#"SELECT kind AS "kind: TreeKind" FROM versions_node WHERE blake3 = $1"#,
		Pg(*hash) as _,
	)
	.fetch_optional(tx.as_executor())
	.await?
	else {
		return Ok(None);
	};

	let node = match kind {
		TreeKind::Internal => {
			let keys = query!(
				r#"
SELECT package.local_name_blake3 AS "local_name_blake3: Pg<CurrentHash>", package_version.version
FROM versions_internal_node_key AS key
INNER JOIN package_version ON package_version.scope=key.scope AND package_version.idx=key.version_idx
INNER JOIN package ON package.scope=package_version.scope AND package.idx=package_version.package_idx
WHERE key.node_blake3 = $1
ORDER BY key.idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?
			.into_iter()
			.map(|r| {
				anyhow::Ok(PackageVersion {
					pkg: LocalNameId::new(r.local_name_blake3.0),
					version: r.version.parse()?,
				})
			})
			.collect::<anyhow::Result<_>>()?;

			let children = query_scalar!(
				r#"
SELECT child_blake3 AS "child_blake3: Pg<CurrentHash>"
FROM versions_internal_node_child
WHERE node_blake3 = $1
ORDER BY idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?
			.into_iter()
			.map(|child| child.0)
			.collect();

			let node =
				TreeInternalNode::new(keys, children).context("tree internal node is illegal")?;
			TreeNode::Internal(Arc::new(node))
		}
		TreeKind::Leaf => {
			let (keys, values) = query!(
				r#"
SELECT
	package.local_name_blake3 AS "local_name_blake3: Pg<CurrentHash>",
	package_version.version,
	package_version.archive_algorithm AS "archive_algorithm: Pg<HashAlgorithm>",
	package_version.archive_digest,
	package_version.manifest_algorithm AS "manifest_algorithm: Pg<HashAlgorithm>",
	package_version.manifest_digest,
	entry.yank_state AS "yank_state: Pg<VersionYankState>"
FROM versions_leaf_node_entry AS entry
INNER JOIN package_version ON package_version.scope=entry.scope AND package_version.idx=entry.version_idx
INNER JOIN package ON package.scope=package_version.scope AND package.idx=package_version.package_idx
WHERE entry.node_blake3 = $1
ORDER BY entry.idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?
			.into_iter()
			.map(|r| {
				let key = PackageVersion {
					pkg: LocalNameId::new(r.local_name_blake3.0),
					version: r.version.parse()?,
				};
				let value = PackageVersionValue {
					archive_hash: Hash::new(r.archive_algorithm.0, r.archive_digest)?,
					manifest_hash: Hash::new(r.manifest_algorithm.0, r.manifest_digest)?,
					yank_state: r.yank_state.map(|state| state.0),
				};
				anyhow::Ok((key, value))
			})
			.collect::<anyhow::Result<Vec<_>>>()?
			.into_iter()
			.unzip();

			let node = TreeLeafNode::new(keys, values).context("tree leaf node is illegal")?;
			TreeNode::Leaf(Arc::new(node))
		}
	};

	Ok(Some(node))
}

async fn package_deprecations_node(
	mut tx: impl AsExecutor,
	hash: &CurrentHash,
) -> anyhow::Result<Option<TreeNode<PackageDeprecationsTree>>> {
	let Some(kind) = query_scalar!(
		r#"SELECT kind AS "kind: TreeKind" FROM deprecations_node WHERE blake3 = $1"#,
		Pg(*hash) as _,
	)
	.fetch_optional(tx.as_executor())
	.await?
	else {
		return Ok(None);
	};

	let node = match kind {
		TreeKind::Internal => {
			let keys = query_scalar!(
				r#"
SELECT package.local_name_blake3 AS "local_name_blake3: Pg<CurrentHash>"
FROM deprecations_internal_node_key AS key
INNER JOIN package ON package.scope=key.scope AND package.idx=key.package_idx
WHERE key.node_blake3 = $1
ORDER BY key.idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?
			.into_iter()
			.map(|name| PackageDeprecation(LocalNameId::new(name.0)))
			.collect();

			let children = query_scalar!(
				r#"
SELECT child_blake3 AS "child_blake3: Pg<CurrentHash>"
FROM deprecations_internal_node_child
WHERE node_blake3 = $1
ORDER BY idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?
			.into_iter()
			.map(|child| child.0)
			.collect();

			let node =
				TreeInternalNode::new(keys, children).context("tree internal node is illegal")?;
			TreeNode::Internal(Arc::new(node))
		}
		TreeKind::Leaf => {
			let (keys, values) = query!(
				r#"
SELECT
	package.local_name_blake3 AS "local_name_blake3: Pg<CurrentHash>",
	entry.reason_algorithm AS "reason_algorithm: Pg<HashAlgorithm>",
	entry.reason_digest,
	plaintext.value
FROM deprecations_leaf_node_entry AS entry
INNER JOIN package ON package.scope=entry.scope AND package.idx=entry.package_idx
INNER JOIN plaintext ON plaintext.digest=entry.reason_digest AND plaintext.algorithm=entry.reason_algorithm
WHERE entry.node_blake3 = $1
ORDER BY entry.idx"#,
				Pg(*hash) as _,
			)
			.fetch_all(tx.as_executor())
			.await?
			.into_iter()
			.map(|r| {
				let key = PackageDeprecation(LocalNameId::new(r.local_name_blake3.0));
				let value = PackageDeprecationValue {
					reason: PackageDeprecationReason::new(
						Hash::new(r.reason_algorithm.0, r.reason_digest)?,
						BoundedStr::new(r.value.unwrap_or_default())?,
					)?,
				};
				anyhow::Ok((key, value))
			})
			.collect::<anyhow::Result<Vec<_>>>()?
			.into_iter()
			.unzip();

			let node = TreeLeafNode::new(keys, values).context("tree leaf node is illegal")?;
			TreeNode::Leaf(Arc::new(node))
		}
	};

	Ok(Some(node))
}

#[async_trait]
impl ScopeReadRepository for PostgresBackend {
	async fn scope_log_size(&self, scope: &ScopeId) -> anyhow::Result<Option<NonZero<u64>>> {
		scope_log_size(&self.pool, scope).await
	}

	async fn scope_log_entry(
		&self,
		scope: ScopeId,
		index: u64,
	) -> anyhow::Result<Option<ScopeEntry>> {
		scope_log_entry(&self.pool, scope, index).await
	}

	async fn scope_log_node(
		&self,
		scope: &ScopeId,
		pos: u64,
	) -> anyhow::Result<Option<CurrentHash>> {
		scope_log_node(&self.pool, scope, pos).await
	}

	async fn scope_log_nodes(
		&self,
		scope: &ScopeId,
		positions: Vec<u64>,
	) -> anyhow::Result<Vec<Option<CurrentHash>>> {
		scope_log_nodes(&self.pool, scope, positions).await
	}
}

#[async_trait]
impl ScopeReadRepository for PostgresTransaction {
	async fn scope_log_size(&self, scope: &ScopeId) -> anyhow::Result<Option<NonZero<u64>>> {
		let mut tx = self.tx.lock().await;
		scope_log_size(&mut *tx, scope).await
	}

	async fn scope_log_entry(
		&self,
		scope: ScopeId,
		index: u64,
	) -> anyhow::Result<Option<ScopeEntry>> {
		let mut tx = self.tx.lock().await;
		scope_log_entry(&mut *tx, scope, index).await
	}

	async fn scope_log_node(
		&self,
		scope: &ScopeId,
		pos: u64,
	) -> anyhow::Result<Option<CurrentHash>> {
		let mut tx = self.tx.lock().await;
		scope_log_node(&mut *tx, scope, pos).await
	}

	async fn scope_log_nodes(
		&self,
		scope: &ScopeId,
		positions: Vec<u64>,
	) -> anyhow::Result<Vec<Option<CurrentHash>>> {
		let mut tx = self.tx.lock().await;
		scope_log_nodes(&mut *tx, scope, positions).await
	}
}

#[async_trait]
impl ScopeTreeReadRepository<ScopeMembersTree> for PostgresBackend {
	async fn scope_tree_node(
		&self,
		hash: &CurrentHash,
	) -> anyhow::Result<Option<TreeNode<ScopeMembersTree>>> {
		scope_members_node(&self.pool, hash).await
	}
}

#[async_trait]
impl ScopeTreeReadRepository<ScopeMembersTree> for PostgresTransaction {
	async fn scope_tree_node(
		&self,
		hash: &CurrentHash,
	) -> anyhow::Result<Option<TreeNode<ScopeMembersTree>>> {
		let mut tx = self.tx.lock().await;
		scope_members_node(&mut *tx, hash).await
	}
}

#[async_trait]
impl ScopeTreeReadRepository<PackageVersionsTree> for PostgresBackend {
	async fn scope_tree_node(
		&self,
		hash: &CurrentHash,
	) -> anyhow::Result<Option<TreeNode<PackageVersionsTree>>> {
		package_versions_node(&self.pool, hash).await
	}
}

#[async_trait]
impl ScopeTreeReadRepository<PackageVersionsTree> for PostgresTransaction {
	async fn scope_tree_node(
		&self,
		hash: &CurrentHash,
	) -> anyhow::Result<Option<TreeNode<PackageVersionsTree>>> {
		let mut tx = self.tx.lock().await;
		package_versions_node(&mut *tx, hash).await
	}
}

#[async_trait]
impl ScopeTreeReadRepository<PackageDeprecationsTree> for PostgresBackend {
	async fn scope_tree_node(
		&self,
		hash: &CurrentHash,
	) -> anyhow::Result<Option<TreeNode<PackageDeprecationsTree>>> {
		package_deprecations_node(&self.pool, hash).await
	}
}

#[async_trait]
impl ScopeTreeReadRepository<PackageDeprecationsTree> for PostgresTransaction {
	async fn scope_tree_node(
		&self,
		hash: &CurrentHash,
	) -> anyhow::Result<Option<TreeNode<PackageDeprecationsTree>>> {
		let mut tx = self.tx.lock().await;
		package_deprecations_node(&mut *tx, hash).await
	}
}

async fn version_idxs(
	tx: &mut sqlx::PgTransaction<'_>,
	scope_idx: i64,
	versions: &[PackageVersion],
) -> anyhow::Result<Vec<i64>> {
	let local_names = versions
		.iter()
		.map(|key| Pg(*key.pkg.hash()))
		.collect::<Vec<_>>();
	let version_strings = versions
		.iter()
		.map(|key| key.version.to_string())
		.collect::<Vec<_>>();

	let idxs = query_scalar!(
		r#"
SELECT package_version.idx
FROM UNNEST($2::BYTEA[], $3::TEXT[]) WITH ORDINALITY AS requested (local_name, version, ord)
INNER JOIN package ON package.scope = $1 AND package.local_name_blake3=requested.local_name
INNER JOIN package_version ON package_version.scope=package.scope AND package_version.package_idx=package.idx AND package_version.version=requested.version
ORDER BY requested.ord"#,
		scope_idx,
		&local_names as _,
		&version_strings,
	)
	.fetch_all(&mut **tx)
	.await?;

	anyhow::ensure!(
		idxs.len() == versions.len(),
		"a package version in the node has no row in this scope"
	);

	Ok(idxs)
}

async fn package_idxs(
	tx: &mut sqlx::PgTransaction<'_>,
	scope_idx: i64,
	packages: &[PackageDeprecation],
) -> anyhow::Result<Vec<i64>> {
	let local_names = packages
		.iter()
		.map(|key| Pg(*key.0.hash()))
		.collect::<Vec<_>>();

	let idxs = query_scalar!(
		r#"
SELECT package.idx
FROM UNNEST($2::BYTEA[]) WITH ORDINALITY AS requested (local_name, ord)
INNER JOIN package ON package.scope = $1 AND package.local_name_blake3=requested.local_name
ORDER BY requested.ord"#,
		scope_idx,
		&local_names as _,
	)
	.fetch_all(&mut **tx)
	.await?;

	anyhow::ensure!(
		idxs.len() == packages.len(),
		"a package in the node has no row in this scope"
	);

	Ok(idxs)
}

#[async_trait]
impl ScopeWriteRepository for PostgresTransaction {
	async fn append_scope_log_nodes(
		&mut self,
		scope: &ScopeId,
		pos: u64,
		elems: Vec<CurrentHash>,
	) -> anyhow::Result<()> {
		let scope_idx = query_scalar!(
			"SELECT idx FROM global_log_scope_genesis_entry WHERE name_blake3 = $1",
			Pg(*scope.hash()) as _,
		)
		.fetch_one(&mut **self.tx.get_mut())
		.await?;

		let positions = (pos..)
			.take(elems.len())
			.map(u64::cast_signed)
			.collect::<Vec<_>>();
		let hashes = elems.into_iter().map(Pg).collect::<Vec<_>>();

		query!(
			r"
INSERT INTO scope_log_node (scope, pos, blake3)
SELECT $1::BIGINT, node.pos, node.blake3
FROM UNNEST($2::BIGINT[], $3::BYTEA[]) AS node (pos, blake3)
ON CONFLICT DO NOTHING",
			scope_idx,
			positions.as_slice(),
			&hashes as _,
		)
		.execute(&mut **self.tx.get_mut())
		.await?;

		Ok(())
	}

	async fn insert_package_version(
		&mut self,
		scope: &ScopeId,
		pkg: &LocalName,
		index: u64,
		package_version: &PackageVersion,
		archive_hash: &Hash,
		manifest_hash: &Hash,
	) -> anyhow::Result<bool> {
		let tx = self.tx.get_mut();

		let record = query!(
			r#"
SELECT global_log_scope_genesis_entry.idx AS "scope_idx!", package.idx AS "package_idx?"
FROM global_log_scope_genesis_entry
LEFT JOIN package ON package.scope=global_log_scope_genesis_entry.idx AND package.local_name_blake3 = $1
WHERE global_log_scope_genesis_entry.name_blake3 = $2"#,
			Pg(*package_version.pkg.hash()) as _,
			Pg(*scope.hash()) as _,
		)
		.fetch_one(&mut **tx)
		.await?;

		let package_idx = if let Some(p) = record.package_idx {
			p
		} else {
			Self::insert_plaintexts(
				tx,
				&[(Hash::from(*package_version.pkg.hash()), Some(pkg.as_str()))],
			)
			.await?;

			query!(
				"INSERT INTO package (scope, idx, local_name_blake3) VALUES ($1, $2, $3)",
				record.scope_idx,
				index.cast_signed(),
				Pg(*package_version.pkg.hash()) as _,
			)
			.execute(&mut **tx)
			.await?;

			index.cast_signed()
		};

		let result = query!(
			"INSERT INTO package_version (scope, idx, package_idx, version, archive_algorithm, archive_digest, manifest_algorithm, manifest_digest) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING",
			record.scope_idx,
			index.cast_signed(),
			package_idx,
			package_version.version.to_string(),
			Pg(archive_hash.algorithm()) as _,
			archive_hash.bytes(),
			Pg(manifest_hash.algorithm()) as _,
			manifest_hash.bytes(),
		)
		.execute(&mut **tx)
		.await?;

		Ok(result.rows_affected() == 1)
	}

	async fn insert_scope_entry(&mut self, entry: &ScopeEntry) -> anyhow::Result<()> {
		let tx = self.tx.get_mut();
		let Entry {
			index,
			published_at,
			payload,
		} = entry;
		let index = *index;
		let pos = leaf_index_to_pos(index);
		let published_at = jiff_to_chrono(*published_at)?;

		let ScopeOpHeader {
			scope_id,
			prev_hash: _,
			post_state,
		} = match payload {
			ScopeEntryPayload::User(p) => p.inner().body.header(),
			ScopeEntryPayload::Admin(op) => op.header(),
		};

		let scope_idx = query_scalar!(
			"SELECT idx FROM global_log_scope_genesis_entry WHERE name_blake3 = $1",
			Pg(*scope_id.hash()) as _,
		)
		.fetch_one(&mut **tx)
		.await?;

		let owner = Self::insert_public_key(tx, &post_state.owner).await?;

		let insert_root = async |tx, ns| {
			query!(
				r"
INSERT INTO scope_log_entry (scope, idx, pos, ns, published_at, owner, scope_members_root_blake3, versions_root_blake3, deprecations_root_blake3)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
				scope_idx,
				index.cast_signed(),
				pos.cast_signed(),
				ns as _,
				published_at,
				owner as _,
				Pg(post_state.scope_members_root.0) as _,
				Pg(post_state.package_versions_root.0) as _,
				Pg(post_state.package_deprecations_root.0) as _,
			)
			.execute(tx)
			.await
		};

		match payload {
			ScopeEntryPayload::User(p) => {
				let UnvalidatedSigned { sig, body } = p.inner();
				let header = body.header();
				let signer_id = Self::insert_public_key(tx, &header.signer).await?;

				let insert_signed = async |tx, kind| {
					query!(
						"INSERT INTO signed_scope_log_entry (scope, idx, op_kind, signer, sig_kind, sig) VALUES ($1, $2, $3, $4, $5, $6)",
						scope_idx,
						index.cast_signed(),
						kind as _,
						signer_id as _,
						Pg(sig.kind()) as _,
						sig.data(),
					)
					.execute(tx)
					.await
				};

				macro_rules! insert_signed {
					($kind:expr) => {{
						insert_root(&mut **tx, ScopeNamespace::Signed).await?;
						insert_signed(&mut **tx, $kind).await?;
					}};
				}

				match body {
					UserScopeOp::AddMember(b) => {
						let consent = b.member().inner();
						let member = Self::insert_public_key(tx, &consent.body.consenter).await?;
						let grant_blake3 = Self::insert_grant(tx, &b.grant).await?;

						insert_signed!(SignedOpKind::AddMember);

						query!(
							"INSERT INTO signed_add_member_scope_log_entry (scope, idx, member, grant_blake3, consent_kind, consent, nonce) VALUES ($1, $2, $3, $4, $5, $6, $7)",
							scope_idx,
							index.cast_signed(),
							member as _,
							grant_blake3 as _,
							Pg(consent.sig.kind()) as _,
							consent.sig.data(),
							consent.body.nonce.as_slice(),
						)
						.execute(&mut **tx)
						.await?;
					}
					UserScopeOp::UpdateMemberGrant(b) => {
						let member = Self::insert_public_key(tx, &b.member.0).await?;
						let grant_blake3 = Self::insert_grant(tx, &b.grant).await?;

						insert_signed!(SignedOpKind::UpdateMemberGrant);

						query!(
							"INSERT INTO signed_update_member_grant_scope_log_entry (scope, idx, member, grant_blake3) VALUES ($1, $2, $3, $4)",
							scope_idx,
							index.cast_signed(),
							member as _,
							grant_blake3 as _,
						)
						.execute(&mut **tx)
						.await?;
					}
					UserScopeOp::RotateKey(b) => {
						let consent = b.new_key().inner();
						let new_key = Self::insert_public_key(tx, &consent.body.consenter).await?;

						insert_signed!(SignedOpKind::RotateKey);

						query!(
							"INSERT INTO signed_rotate_key_scope_log_entry (scope, idx, new_key, consent_kind, consent, nonce) VALUES ($1, $2, $3, $4, $5, $6)",
							scope_idx,
							index.cast_signed(),
							new_key as _,
							Pg(consent.sig.kind()) as _,
							consent.sig.data(),
							consent.body.nonce.as_slice(),
						)
						.execute(&mut **tx)
						.await?;

						label::move_to_key(tx, scope_idx, signer_id, new_key).await?;
						contact::share_contact(tx, signer_id, new_key).await?;
					}
					UserScopeOp::RemoveMember(b) => {
						let member = match &b.member {
							Some(m) => Some(Self::insert_public_key(tx, &m.0).await?),
							None => None,
						};

						insert_signed!(SignedOpKind::RemoveMember);

						query!(
							"INSERT INTO signed_remove_member_scope_log_entry (scope, idx, member) VALUES ($1, $2, $3)",
							scope_idx,
							index.cast_signed(),
							member as _,
						)
						.execute(&mut **tx)
						.await?;

						label::remove(tx, scope_idx, member.unwrap_or(signer_id)).await?;
					}
					UserScopeOp::TransferOwnership(b) => {
						let consent = b.new_owner().inner();
						insert_signed!(SignedOpKind::TransferOwnership);

						query!(
							"INSERT INTO signed_transfer_ownership_scope_log_entry (scope, idx, consent_kind, consent, nonce) VALUES ($1, $2, $3, $4, $5)",
							scope_idx,
							index.cast_signed(),
							Pg(consent.sig.kind()) as _,
							consent.sig.data(),
							consent.body.nonce.as_slice(),
						)
						.execute(&mut **tx)
						.await?;

						label::remove(tx, scope_idx, signer_id).await?;
					}
					UserScopeOp::PublishVersion(_) => {
						insert_signed!(SignedOpKind::PublishVersion);

						query!(
							"INSERT INTO signed_publish_version_scope_log_entry (scope, idx) VALUES ($1, $2)",
							scope_idx,
							index.cast_signed(),
						)
						.execute(&mut **tx)
						.await?;
					}
					UserScopeOp::SetYanked(b) => {
						let PackageVersion { pkg, version } = &b.package_version;

						insert_signed!(SignedOpKind::SetYanked);

						let result = query!(
							r"
INSERT INTO signed_set_yanked_scope_log_entry (scope, idx, version_idx, yanked)
SELECT $1::BIGINT, $2::BIGINT, package_version.idx, $3::BOOLEAN
FROM package_version
INNER JOIN package ON package.scope=package_version.scope AND package.idx=package_version.package_idx
WHERE package.scope = $1 AND package.local_name_blake3 = $4 AND package_version.version = $5",
							scope_idx,
							index.cast_signed(),
							b.yanked,
							Pg(*pkg.hash()) as _,
							version.to_string(),
						)
						.execute(&mut **tx)
						.await?;

						anyhow::ensure!(
							result.rows_affected() == 1,
							"package version {} has no row in this scope",
							b.package_version
						);
					}
					UserScopeOp::SetDeprecation(b) => {
						let package_idx = query_scalar!(
							"SELECT idx FROM package WHERE scope = $1 AND local_name_blake3 = $2",
							scope_idx,
							Pg(*b.pkg.hash()) as _,
						)
						.fetch_one(&mut **tx)
						.await?;

						let reason_hash = match &b.state {
							Some(state) => Some(
								Self::insert_deprecation_reasons(tx, &[&state.reason])
									.await?
									.pop()
									.context("deprecation reason wasn't stored")?,
							),
							None => None,
						};

						insert_signed!(SignedOpKind::SetDeprecation);

						query!(
							"INSERT INTO signed_set_deprecation_scope_log_entry (scope, idx, package_idx, reason_algorithm, reason_digest) VALUES ($1, $2, $3, $4, $5)",
							scope_idx,
							index.cast_signed(),
							package_idx,
							reason_hash.map(|hash| Pg(hash.algorithm())) as _,
							reason_hash.as_ref().map(Hash::bytes),
						)
						.execute(&mut **tx)
						.await?;
					}
				}
			}
			ScopeEntryPayload::Admin(op) => {
				let insert_admin = async |tx, kind| {
					query!(
						"INSERT INTO admin_scope_log_entry (scope, idx, op_kind) VALUES ($1, $2, $3)",
						scope_idx,
						index.cast_signed(),
						kind as _,
					)
					.execute(tx)
					.await
				};

				macro_rules! insert_admin {
					($kind:expr) => {{
						insert_root(&mut **tx, ScopeNamespace::Admin).await?;
						insert_admin(&mut **tx, $kind).await?;
					}};
				}

				match op {
					AdminScopeOp::TransferOwnership(b) => {
						let new_owner = Self::insert_public_key(tx, &b.new_owner).await?;

						insert_admin!(AdminOpKind::TransferOwnership);

						query!(
							"INSERT INTO admin_transfer_ownership_scope_log_entry (scope, idx, new_owner) VALUES ($1, $2, $3)",
							scope_idx,
							index.cast_signed(),
							new_owner as _,
						)
						.execute(&mut **tx)
						.await?;
					}
					AdminScopeOp::SetYanked(b) => {
						insert_admin!(AdminOpKind::SetYanked);

						let result = query!(
							r"
INSERT INTO admin_set_yanked_scope_log_entry (scope, idx, version_idx, yanked)
SELECT $1::BIGINT, $2::BIGINT, package_version.idx, $3::BOOLEAN
FROM package_version
INNER JOIN package ON package.scope=package_version.scope AND package.idx=package_version.package_idx
WHERE package.scope = $1 AND package.local_name_blake3 = $4 AND package_version.version = $5",
							scope_idx,
							index.cast_signed(),
							b.yanked,
							Pg(*b.pkg.hash()) as _,
							b.version.to_string(),
						)
						.execute(&mut **tx)
						.await?;

						anyhow::ensure!(
							result.rows_affected() == 1,
							"package {} version {} has no row in this scope",
							b.pkg,
							b.version
						);
					}
				}
			}
		}

		Ok(())
	}
}

#[async_trait]
impl ScopeTreeWriteRepository<ScopeMembersTree> for PostgresTransaction {
	async fn store_scope_nodes(
		&mut self,
		_scope: &ScopeId,
		nodes: Vec<(HasherOutput<ScopeMembersTree>, TreeNode<ScopeMembersTree>)>,
	) -> anyhow::Result<()> {
		let tx = self.tx.get_mut();

		for (hash, node) in nodes {
			let kind = match &node {
				TreeNode::Leaf(_) => TreeKind::Leaf,
				TreeNode::Internal(_) => TreeKind::Internal,
			};

			let result = query!(
				"INSERT INTO scope_members_node (blake3, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING",
				Pg(hash) as _,
				kind as _,
			)
			.execute(&mut **tx)
			.await?;
			if result.rows_affected() == 0 {
				continue;
			}

			match &node {
				TreeNode::Leaf(node) => {
					let keys = node
						.keys()
						.iter()
						.map(|member| &member.0)
						.collect::<Vec<_>>();
					let members = Self::insert_public_keys(tx, &keys).await?;

					let grants = node
						.values()
						.iter()
						.map(|value| &value.grant)
						.collect::<Vec<_>>();
					let grants = Self::insert_grants(tx, &grants).await?;

					query!(
						r"
INSERT INTO scope_members_leaf_node_entry (node_blake3, idx, member, grant_blake3)
SELECT $1::BYTEA, (entry.ord - 1)::SMALLINT, entry.member, entry.grant_blake3
FROM UNNEST($2::BYTEA[], $3::BYTEA[]) WITH ORDINALITY AS entry (member, grant_blake3, ord)",
						Pg(hash) as _,
						&members as _,
						&grants as _,
					)
					.execute(&mut **tx)
					.await?;
				}
				TreeNode::Internal(node) => {
					let keys = node
						.keys()
						.iter()
						.map(|member| &member.0)
						.collect::<Vec<_>>();
					let members = Self::insert_public_keys(tx, &keys).await?;

					query!(
						r"
INSERT INTO scope_members_internal_node_key (node_blake3, idx, member)
SELECT $1::BYTEA, (key.ord - 1)::SMALLINT, key.member
FROM UNNEST($2::BYTEA[]) WITH ORDINALITY AS key (member, ord)",
						Pg(hash) as _,
						&members as _,
					)
					.execute(&mut **tx)
					.await?;

					let children = node.children().iter().copied().map(Pg).collect::<Vec<_>>();

					query!(
						r"
INSERT INTO scope_members_internal_node_child (node_blake3, idx, child_blake3)
SELECT $1::BYTEA, (child.ord - 1)::SMALLINT, child.blake3
FROM UNNEST($2::BYTEA[]) WITH ORDINALITY AS child (blake3, ord)",
						Pg(hash) as _,
						&children as _,
					)
					.execute(&mut **tx)
					.await?;
				}
			}
		}

		Ok(())
	}
}

#[async_trait]
impl ScopeTreeWriteRepository<PackageVersionsTree> for PostgresTransaction {
	async fn store_scope_nodes(
		&mut self,
		scope: &ScopeId,
		nodes: Vec<(
			HasherOutput<PackageVersionsTree>,
			TreeNode<PackageVersionsTree>,
		)>,
	) -> anyhow::Result<()> {
		let tx = self.tx.get_mut();
		let scope_idx = query_scalar!(
			"SELECT idx FROM global_log_scope_genesis_entry WHERE name_blake3 = $1",
			Pg(*scope.hash()) as _,
		)
		.fetch_one(&mut **tx)
		.await?;

		for (hash, node) in nodes {
			let kind = match &node {
				TreeNode::Leaf(_) => TreeKind::Leaf,
				TreeNode::Internal(_) => TreeKind::Internal,
			};

			let result = query!(
				"INSERT INTO versions_node (blake3, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING",
				Pg(hash) as _,
				kind as _,
			)
			.execute(&mut **tx)
			.await?;
			if result.rows_affected() == 0 {
				continue;
			}

			match &node {
				TreeNode::Leaf(node) => {
					let version_idxs = version_idxs(tx, scope_idx, node.keys().as_slice()).await?;
					let yank_states = node
						.values()
						.iter()
						.map(|value| value.yank_state.map(Pg))
						.collect::<Vec<_>>();

					query!(
						r"
INSERT INTO versions_leaf_node_entry (node_blake3, idx, scope, version_idx, yank_state)
SELECT $1::BYTEA, (entry.ord - 1)::SMALLINT, $2::BIGINT, entry.version_idx, entry.yank_state
FROM UNNEST($3::BIGINT[], $4::version_yank_state[]) WITH ORDINALITY AS entry (version_idx, yank_state, ord)",
						Pg(hash) as _,
						scope_idx,
						&version_idxs,
						&yank_states as _,
					)
					.execute(&mut **tx)
					.await?;
				}
				TreeNode::Internal(node) => {
					let version_idxs = version_idxs(tx, scope_idx, node.keys().as_slice()).await?;

					query!(
						r"
INSERT INTO versions_internal_node_key (node_blake3, idx, scope, version_idx)
SELECT $1::BYTEA, (key.ord - 1)::SMALLINT, $2::BIGINT, key.version_idx
FROM UNNEST($3::BIGINT[]) WITH ORDINALITY AS key (version_idx, ord)",
						Pg(hash) as _,
						scope_idx,
						&version_idxs,
					)
					.execute(&mut **tx)
					.await?;

					let children = node.children().iter().copied().map(Pg).collect::<Vec<_>>();

					query!(
						r"
INSERT INTO versions_internal_node_child (node_blake3, idx, child_blake3)
SELECT $1::BYTEA, (child.ord - 1)::SMALLINT, child.blake3
FROM UNNEST($2::BYTEA[]) WITH ORDINALITY AS child (blake3, ord)",
						Pg(hash) as _,
						&children as _,
					)
					.execute(&mut **tx)
					.await?;
				}
			}
		}

		Ok(())
	}
}

#[async_trait]
impl ScopeTreeWriteRepository<PackageDeprecationsTree> for PostgresTransaction {
	async fn store_scope_nodes(
		&mut self,
		scope: &ScopeId,
		nodes: Vec<(
			HasherOutput<PackageDeprecationsTree>,
			TreeNode<PackageDeprecationsTree>,
		)>,
	) -> anyhow::Result<()> {
		let tx = self.tx.get_mut();
		let scope_idx = query_scalar!(
			"SELECT idx FROM global_log_scope_genesis_entry WHERE name_blake3 = $1",
			Pg(*scope.hash()) as _,
		)
		.fetch_one(&mut **tx)
		.await?;

		for (hash, node) in nodes {
			let kind = match &node {
				TreeNode::Leaf(_) => TreeKind::Leaf,
				TreeNode::Internal(_) => TreeKind::Internal,
			};

			let result = query!(
				"INSERT INTO deprecations_node (blake3, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING",
				Pg(hash) as _,
				kind as _,
			)
			.execute(&mut **tx)
			.await?;
			if result.rows_affected() == 0 {
				continue;
			}

			match &node {
				TreeNode::Leaf(node) => {
					let package_idxs = package_idxs(tx, scope_idx, node.keys().as_slice()).await?;

					let reasons = node
						.values()
						.iter()
						.map(|value| &value.reason)
						.collect::<Vec<_>>();
					let reason_hashes = Self::insert_deprecation_reasons(tx, &reasons).await?;
					let reason_algorithms = reason_hashes
						.iter()
						.map(|hash| Pg(hash.algorithm()))
						.collect::<Vec<_>>();
					let reason_digests = reason_hashes.iter().map(Hash::bytes).collect::<Vec<_>>();

					query!(
						r"
INSERT INTO deprecations_leaf_node_entry (node_blake3, idx, scope, package_idx, reason_algorithm, reason_digest)
SELECT $1::BYTEA, (entry.ord - 1)::SMALLINT, $2::BIGINT, entry.package_idx, entry.reason_algorithm, entry.reason_digest
FROM UNNEST($3::BIGINT[], $4::hash_algorithm[], $5::BYTEA[]) WITH ORDINALITY AS entry (package_idx, reason_algorithm, reason_digest, ord)",
						Pg(hash) as _,
						scope_idx,
						&package_idxs,
						&reason_algorithms as _,
						&reason_digests as _,
					)
					.execute(&mut **tx)
					.await?;
				}
				TreeNode::Internal(node) => {
					let package_idxs = package_idxs(tx, scope_idx, node.keys().as_slice()).await?;

					query!(
						r"
INSERT INTO deprecations_internal_node_key (node_blake3, idx, scope, package_idx)
SELECT $1::BYTEA, (key.ord - 1)::SMALLINT, $2::BIGINT, key.package_idx
FROM UNNEST($3::BIGINT[]) WITH ORDINALITY AS key (package_idx, ord)",
						Pg(hash) as _,
						scope_idx,
						&package_idxs,
					)
					.execute(&mut **tx)
					.await?;

					let children = node.children().iter().copied().map(Pg).collect::<Vec<_>>();

					query!(
						r"
INSERT INTO deprecations_internal_node_child (node_blake3, idx, child_blake3)
SELECT $1::BYTEA, (child.ord - 1)::SMALLINT, child.blake3
FROM UNNEST($2::BYTEA[]) WITH ORDINALITY AS child (blake3, ord)",
						Pg(hash) as _,
						&children as _,
					)
					.execute(&mut **tx)
					.await?;
				}
			}
		}

		Ok(())
	}
}

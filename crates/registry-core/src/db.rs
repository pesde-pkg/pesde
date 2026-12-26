use std::collections::HashMap;
use std::num::NonZero;

use async_trait::async_trait;
use pesde::bounded::BoundedStr;
use pesde::jiff;
use pesde::registry::*;
use pesde::signature::PublicKey;

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct StoreError(pub anyhow::Error);

#[derive(Debug, Clone, Copy)]
#[must_use]
pub enum PermissionWidth<'a> {
	OnlySelf,
	Package(&'a LocalNameId),
	Owner,
}

#[must_use]
pub enum ExistingScopeLockResult {
	Ok {
		tx: Box<dyn ScopeWriteTransaction>,
		scope_size: NonZero<u64>,
	},
	Unauthorized,
	DoesntExist,
}

#[must_use]
pub enum CreatingScopeLockResult {
	Ok {
		tx: Box<dyn GlobalWriteTransaction>,
		global_size: u64,
	},
	AlreadyExists,
}

#[async_trait]
pub trait Backend:
	Send
	+ Sync
	+ crate::features::global::GlobalReadRepository
	+ crate::features::scope::ScopeReadRepository
{
	async fn begin_write_existing(
		&self,
		scope_id: &ScopeId,
		user: &PublicKey,
		permission_width: PermissionWidth<'_>,
	) -> anyhow::Result<ExistingScopeLockResult>;

	async fn begin_write_creating(
		&self,
		scope_id: &ScopeId,
	) -> anyhow::Result<CreatingScopeLockResult>;

	async fn is_key_locked(&self, key: &PublicKey) -> anyhow::Result<bool>;

	async fn key_email(&self, key: &PublicKey) -> anyhow::Result<Option<EmailResponse>>;

	async fn request_email(
		&self,
		key: &PublicKey,
		email: &str,
		token: &str,
		signed_at: jiff::Timestamp,
	) -> anyhow::Result<bool>;

	async fn verify_email(&self, token: &str) -> anyhow::Result<bool>;

	async fn scope_labels(
		&self,
		scope_id: &ScopeId,
		viewer: &PublicKey,
	) -> anyhow::Result<Option<HashMap<PublicKey, BoundedStr<MAX_LABEL_LEN>>>>;
}

#[async_trait]
pub trait ScopeWriteTransaction: crate::features::scope::ScopeWriteRepository {
	async fn require_unlocked_key(&mut self, key: &PublicKey) -> anyhow::Result<bool>;
	async fn lock_key(&mut self, key: &PublicKey) -> anyhow::Result<bool>;
	async fn set_label(&mut self, request: &SetLabel) -> anyhow::Result<bool>;
	async fn commit(self: Box<Self>) -> anyhow::Result<()>;
	async fn rollback(self: Box<Self>) -> anyhow::Result<()>;
}

#[async_trait]
pub trait GlobalWriteTransaction: crate::features::global::GlobalWriteRepository {
	fn into_scope_transaction(self: Box<Self>) -> Box<dyn ScopeWriteTransaction>;

	async fn rollback(self: Box<Self>) -> anyhow::Result<()>;
}

use actix_web::HttpResponse;
use actix_web::ResponseError;
use pesde_registry_core::db::StoreError;

use crate::shared::error::Category;
use crate::shared::error::http_response;
use crate::shared::log::FromLogError;
use crate::shared::tree::FromTreeError;

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
	#[error(transparent)]
	Internal(#[from] anyhow::Error),

	#[error("an api configuration parameter was ignored; rebuild request in respect of it")]
	ApiParameterIgnored,

	#[error(transparent)]
	Merkleberg(#[from] pesde::merkleberg::Error),

	#[error("version publishing must go through its designated endpoint")]
	PublishVersionInPostEntry,

	#[error("scope doesn't exist")]
	ScopeNotFound,

	#[error("scope or requested entry doesn't exist")]
	EntryNotFound,

	#[error("scope write not authorised")]
	Unauthorized,

	#[error("`prev_hash` doesn't match")]
	InvalidPrevHash,

	#[error("grant plaintext names are required")]
	GrantPlaintextRequired,

	#[error("deprecation reason plaintext is required")]
	ReasonPlaintextRequired,

	#[error("key is locked")]
	KeyLocked,

	#[error("key still owns or is a member of a scope, so it cannot be locked")]
	KeyInUse,

	#[error("key lock request doesn't match the operation")]
	InvalidLock,

	#[error("labels cannot contain control characters")]
	InvalidLabel,

	#[error("request is too old or too far in the future; check your clock")]
	StaleRequest,

	#[error("a newer label was already set")]
	LabelSuperseded,

	#[error("cannot treat scope owner as a member")]
	OwnerAsMember,

	#[error("cannot change key to the same one")]
	KeyChangeNoChange,

	#[error("cannot change grant to the same one")]
	GrantNoChange,

	#[error("key already exists")]
	KeyAlreadyExists,

	#[error("key isn't a scope member")]
	KeyNotFound,

	#[error("already in expected state")]
	AlreadyInState,

	#[error("version doesn't exist")]
	VersionNotFound,

	#[error("version is admin yanked and therefore cannot be modified")]
	VersionAdminYanked,

	#[error("invalid tree root")]
	ComputedRootDifferent,

	#[error("invalid scope state")]
	InvalidScopeState,
}

impl ResponseError for Error {
	fn error_response(&self) -> HttpResponse {
		let category = match self {
			Error::Internal(_) => Category::Internal,
			Error::ApiParameterIgnored
			| Error::Merkleberg(pesde::merkleberg::Error::GenProofForInvalidLeaves) => Category::BadRequest,
			Error::Merkleberg(_) => Category::Internal,
			Error::PublishVersionInPostEntry => Category::BadRequest,
			Error::ScopeNotFound | Error::EntryNotFound => Category::NotFound,
			Error::InvalidPrevHash
			| Error::KeyAlreadyExists
			| Error::AlreadyInState
			| Error::VersionAdminYanked
			| Error::KeyLocked
			| Error::KeyInUse
			| Error::LabelSuperseded => Category::Conflict,
			Error::GrantPlaintextRequired
			| Error::ReasonPlaintextRequired
			| Error::OwnerAsMember
			| Error::KeyChangeNoChange
			| Error::GrantNoChange
			| Error::KeyNotFound
			| Error::VersionNotFound
			| Error::ComputedRootDifferent
			| Error::InvalidScopeState
			| Error::InvalidLock
			| Error::InvalidLabel
			| Error::StaleRequest => Category::BadRequest,
			Error::Unauthorized => Category::Unauthorized,
		};
		http_response(category, self)
	}
}

impl FromLogError for Error {}
impl From<StoreError> for Error {
	fn from(value: StoreError) -> Self {
		Error::Internal(value.0)
	}
}
impl FromTreeError for Error {
	fn root_mismatch() -> Self {
		Error::ComputedRootDifferent
	}
}

use actix_web::HttpResponse;
use actix_web::ResponseError;

use crate::shared::error::Category;
use crate::shared::error::http_response;

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
	#[error(transparent)]
	Internal(#[from] anyhow::Error),

	#[error("an api configuration parameter was ignored; rebuild request in respect of it")]
	ApiParameterIgnored,

	#[error("key isn't known to this registry")]
	UnknownKey,

	#[error("key is unknown or locked, or a newer change was already applied")]
	NotApplied,

	#[error("invalid email address")]
	InvalidEmail,

	#[error("invalid verification token")]
	InvalidToken,

	#[error("request is too old or too far in the future; check your clock")]
	StaleRequest,
}

impl ResponseError for Error {
	fn error_response(&self) -> HttpResponse {
		let category = match self {
			Error::Internal(_) => Category::Internal,
			Error::ApiParameterIgnored
			| Error::InvalidEmail
			| Error::InvalidToken
			| Error::StaleRequest => Category::BadRequest,
			Error::UnknownKey => Category::NotFound,
			Error::NotApplied => Category::Conflict,
		};
		http_response(category, self)
	}
}

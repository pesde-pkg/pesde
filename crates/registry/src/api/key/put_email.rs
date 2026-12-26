use actix_web::HttpResponse;
use actix_web::Responder;
use actix_web::put;
use actix_web::web;
use pesde::registry::*;
use pesde_registry_core::db::Backend;

use crate::Db;
use crate::api::key::error::Error;
use crate::shared::is_fresh;

#[put("/key/email")]
pub(super) async fn http_v2(
	db: Db,
	body: web::Json<Signed<SetEmail>>,
	api_config: web::Data<ApiConfig>,
) -> Result<impl Responder, Error> {
	handler(db.as_ref(), body.into_inner(), &api_config).await?;

	Ok(HttpResponse::NoContent().finish())
}

async fn handler(
	db: &dyn Backend,
	payload: Signed<SetEmail>,
	api_config: &ApiConfig,
) -> Result<(), Error> {
	if !api_config.accepts_signed(payload.inner()) {
		return Err(Error::ApiParameterIgnored);
	}

	let request = &payload.inner().body;
	if !is_fresh(request.requested_at) {
		return Err(Error::StaleRequest);
	}

	let email: &str = &request.email;
	if !email.is_empty()
		&& (!email.contains('@') || email.chars().any(|c| c.is_whitespace() || c.is_control()))
	{
		return Err(Error::InvalidEmail);
	}

	let token = if email.is_empty() {
		String::new()
	} else {
		format!("{:032x}", rand::random::<u128>())
	};

	if !db
		.request_email(&request.signer, email, &token, request.requested_at)
		.await?
	{
		return Err(Error::NotApplied);
	}

	// TODO
	if !token.is_empty() && !db.verify_email(&token).await? {
		return Err(Error::InvalidToken);
	}

	Ok(())
}

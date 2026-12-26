use actix_web::HttpResponse;
use actix_web::Responder;
use actix_web::web;
use pesde::registry::*;
use pesde_registry_core::db::Backend;

use crate::Db;
use crate::api::key::error::Error;
use crate::shared::is_fresh;

pub(super) fn http_v2(cfg: &mut actix_web::web::ServiceConfig) {
	cfg.service(web::resource("/key/email").route(
		web::method(actix_web::http::Method::from_bytes(b"QUERY").unwrap()).to(http_v2_impl),
	));
}

async fn http_v2_impl(
	db: Db,
	body: web::Json<Signed<ReadEmail>>,
	api_config: web::Data<ApiConfig>,
) -> Result<impl Responder, Error> {
	let email = handler(db.as_ref(), body.into_inner(), &api_config).await?;

	Ok(HttpResponse::Ok().json(email))
}

async fn handler(
	db: &dyn Backend,
	payload: Signed<ReadEmail>,
	api_config: &ApiConfig,
) -> Result<EmailResponse, Error> {
	if !api_config.accepts_signed(payload.inner()) {
		return Err(Error::ApiParameterIgnored);
	}

	let request = &payload.inner().body;
	if !is_fresh(request.requested_at) {
		return Err(Error::StaleRequest);
	}

	db.key_email(&request.signer)
		.await?
		.ok_or(Error::UnknownKey)
}

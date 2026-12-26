use actix_web::HttpResponse;
use actix_web::Responder;
use actix_web::post;
use actix_web::web;
use pesde::registry::*;
use pesde_registry_core::db::Backend;

use crate::Db;
use crate::api::key::error::Error;

#[post("/key/email/verify")]
pub(super) async fn http_v2(db: Db, body: web::Json<VerifyEmail>) -> Result<impl Responder, Error> {
	handler(db.as_ref(), body.into_inner()).await?;

	Ok(HttpResponse::NoContent().finish())
}

async fn handler(db: &dyn Backend, request: VerifyEmail) -> Result<(), Error> {
	if !db.verify_email(&request.token).await? {
		return Err(Error::InvalidToken);
	}

	Ok(())
}

use actix_web::HttpResponse;
use actix_web::Responder;
use actix_web::put;
use actix_web::web;
use pesde::merkle_bplustree::MerkleBPlusTree;
use pesde::registry::*;
use pesde_registry_core::db::Backend;
use pesde_registry_core::db::ExistingScopeLockResult;
use pesde_registry_core::db::PermissionWidth;
use pesde_registry_core::features::scope::Nodes;
use pesde_registry_core::features::scope::ScopeTreeReadRepository;

use crate::Db;
use crate::api::scope::error::Error;
use crate::shared::db::run_tx;
use crate::shared::is_fresh;

#[put("/scope/label")]
pub(super) async fn http_v2(
	db: Db,
	body: web::Json<Signed<SetLabel>>,
	api_config: web::Data<ApiConfig>,
) -> Result<impl Responder, Error> {
	handler(db.as_ref(), body.into_inner(), &api_config).await?;

	Ok(HttpResponse::NoContent().finish())
}

async fn handler(
	db: &dyn Backend,
	payload: Signed<SetLabel>,
	api_config: &ApiConfig,
) -> Result<(), Error> {
	if !api_config.accepts_signed(payload.inner()) {
		return Err(Error::ApiParameterIgnored);
	}

	let request = &payload.inner().body;
	if !is_fresh(request.requested_at) {
		return Err(Error::StaleRequest);
	}
	if request.label.chars().any(char::is_control) {
		return Err(Error::InvalidLabel);
	}

	let (tx, scope_size) = match db
		.begin_write_existing(&request.scope_id, &request.signer, PermissionWidth::Owner)
		.await?
	{
		ExistingScopeLockResult::Ok { tx, scope_size } => (tx, scope_size),
		ExistingScopeLockResult::DoesntExist => return Err(Error::ScopeNotFound),
		ExistingScopeLockResult::Unauthorized => return Err(Error::Unauthorized),
	};

	run_tx(tx, async move |tx| {
		let request = &payload.inner().body;
		let tip = tx
			.scope_log_entry(request.scope_id, scope_size.get() - 1)
			.await?
			.ok_or(Error::ScopeNotFound)?;
		let state = &tip.payload.header().post_state;

		if request.key != state.owner {
			let node = ScopeTreeReadRepository::<ScopeMembersTree>::scope_tree_node(
				&*tx,
				&state.scope_members_root.0,
			)
			.await?
			.ok_or(Error::KeyNotFound)?;
			let tree = MerkleBPlusTree::from_root(node, Nodes(&*tx), Default::default());

			if tree.get(&ScopeMember(request.key.clone())).await?.is_none() {
				return Err(Error::KeyNotFound);
			}
		}

		if !tx.set_label(request).await? {
			return Err(Error::LabelSuperseded);
		}

		Ok(())
	})
	.await
}

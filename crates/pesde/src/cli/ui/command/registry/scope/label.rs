use anyhow::Context as _;
use clap::Args;
use pesde::bounded::BoundedStr;
use pesde::jiff::Timestamp;
use pesde::registry::*;
use pesde::signature::PublicKey;

use crate::cli::ui::command::registry::scope::ScopeCommandContext;
use crate::cli::ui::public_key::UserInputPublicKey;
use crate::cli::ui::signature::SignatureSourceArgs;

/// Sets a label for the owner or a member of the scope
#[derive(Debug, Args)]
pub struct LabelCommand {
	/// The public key of the identity to label
	key: UserInputPublicKey,

	/// The label to set for the public key or empty to unset
	label: BoundedStr<MAX_LABEL_LEN>,

	#[command(flatten)]
	source: SignatureSourceArgs,
}

impl LabelCommand {
	pub async fn run(self, ctx: ScopeCommandContext) -> anyhow::Result<()> {
		let owner = ctx
			.client()
			.scope_head(&ScopeId::from(ctx.scope()))
			.await?
			.context("scope does not exist")?
			.tip
			.entry
			.payload
			.header()
			.post_state
			.owner
			.clone();

		set_label(&ctx, owner, self.key.key, self.label, &self.source).await?;

		println!("label updated");

		Ok(())
	}
}

pub(super) async fn set_label(
	ctx: &ScopeCommandContext,
	owner: PublicKey,
	key: PublicKey,
	label: BoundedStr<MAX_LABEL_LEN>,
	source: &SignatureSourceArgs,
) -> anyhow::Result<()> {
	let request = source
		.signed(
			ctx,
			SetLabel {
				signer: owner,
				requested_at: Timestamp::now(),
				scope_id: ScopeId::from(ctx.scope()),
				key,
				label,
			},
		)
		.await?;

	ctx.client().set_label(&request).await
}

use anyhow::Context as _;
use clap::Args;
use pesde::bounded::BoundedStr;
use pesde::registry::*;

use crate::cli::registry::TreeUpdate;
use crate::cli::ui::command::registry::scope::ScopeCommandContext;
use crate::cli::ui::command::registry::scope::label::set_label;
use crate::cli::ui::scope_grant::ScopeGrantArgs;
use crate::cli::ui::signature::SignatureSourceArgs;

/// Adds a member to a scope
#[derive(Debug, Args)]
pub struct AddMemberCommand {
	/// The member's consent message
	message: Box<str>,

	#[command(flatten)]
	grant: ScopeGrantArgs,

	#[command(flatten)]
	source: SignatureSourceArgs,

	/// An optional label to associate with the member's public key
	#[arg(long, default_value_t = Default::default())]
	label: BoundedStr<MAX_LABEL_LEN>,
}

impl AddMemberCommand {
	pub async fn run(self, ctx: ScopeCommandContext) -> anyhow::Result<()> {
		let consent = fast32::base64::RFC4648_NOPAD
			.decode_str(&self.message)
			.context("malformed message")?;

		let consent: UnvalidatedSigned<UnvalidatedConsent> =
			serde_json::from_slice(&consent).context("failed to parse message")?;

		let scope_id = ScopeId::from(ctx.scope());

		let consent = Consent::<AddMemberUserScopeOpBody>::new(&scope_id, consent)
			// check to avoid sending redundant requests
			.context("consent was not for the expected scope or had a malformed signature")?
			.into_inner();

		let grant = self.grant.get()?;
		let member = consent.body.consenter.clone();

		eprintln!("scope: {}", ctx.scope());
		eprintln!("member public key: {}", consent.body.consenter);
		eprintln!(
			"member nonce: {}",
			fast32::base32::CROCKFORD_LOWER.encode(&consent.body.nonce)
		);

		eprintln!(
			"WARNING: you are about to push an operation to the registry that will add a member to the scope"
		);

		eprintln!();

		ctx.signature_lecture()?;

		let client = ctx.client();

		let tip_entry = client
			.scope_head(&scope_id)
			.await?
			.context("scope does not exist")?
			.tip
			.entry;

		let mut scope_state = tip_entry.payload.header().post_state.clone();

		scope_state.scope_members_root = client
			.tree_transition(
				&scope_state.scope_members_root,
				[TreeUpdate::Insert {
					key: ScopeMember(consent.body.consenter.clone()),
					value: ScopeMemberValue {
						grant: grant.clone(),
					},
				}],
			)
			.await?;

		let owner = scope_state.owner.clone();

		let body = AddMemberUserScopeOpBody::new(
			UserScopeOpHeader {
				signer: scope_state.owner.clone(),
				common: ScopeOpHeader {
					scope_id,
					prev_hash: tip_entry.hash(),
					post_state: scope_state,
				},
			},
			consent,
			grant,
		)
		.context("failed to construct add member operation")?;

		let body = self
			.source
			.signed(&ctx, UserScopeOp::AddMember(body))
			.await?;
		let body = ScopeEntryPayload::User(body);

		let response = client.post_scope_entry(&body).await?;

		println!(
			"successfully added member to scope. server operation timestamp: {}",
			response.published_at
		);

		if !self.label.is_empty() {
			set_label(&ctx, owner, member, self.label, &self.source).await?;
		}

		Ok(())
	}
}

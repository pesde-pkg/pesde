use std::collections::HashMap;

use anyhow::Context as _;
use clap::Args;
use futures::TryStreamExt as _;
use pesde::jiff::Timestamp;
use pesde::registry::*;

use crate::cli::ui::command::registry::scope::ScopeCommandContext;
use crate::cli::ui::public_key::UserInputPublicKey;
use crate::cli::ui::signature::SignatureSourceArgs;

/// Lists the members of a scope
#[derive(Debug, Args)]
pub struct MembersCommand {
	/// The public key to use for signing the request. If not specified, the default key associated with the registry will be used
	///
	/// If the key is a member of the scope, the labels of all members will be shown. Otherwise, only the public keys will be shown
	#[arg(long)]
	public_key: Option<UserInputPublicKey>,

	#[command(flatten)]
	source: SignatureSourceArgs,
}

impl MembersCommand {
	pub async fn run(self, ctx: ScopeCommandContext) -> anyhow::Result<()> {
		let scope_id = ScopeId::from(ctx.scope());
		let client = ctx.client();

		let scope_head = client
			.scope_head(&scope_id)
			.await?
			.context("scope does not exist")?;
		let state = &scope_head.tip.entry.payload.header().post_state;

		let members = client
			.tree_entries(&state.scope_members_root)
			.await?
			.map_ok(|(member, _)| member.0)
			.try_collect::<Vec<_>>()
			.await?;

		let signer = match self.public_key {
			Some(public_key) => Some(public_key.key),
			None => ctx
				.cli_config()
				.await?
				.identities
				.get(client.url())
				.cloned(),
		}
		.filter(|signer| *signer == state.owner || members.contains(signer));

		let labels = if let Some(signer) = signer {
			let request = self
				.source
				.signed(
					&ctx,
					ReadLabels {
						signer,
						requested_at: Timestamp::now(),
						scope_id,
					},
				)
				.await?;
			client.labels(&request).await?
		} else {
			eprintln!("labels are only visible to the owner and members of the scope");
			HashMap::new()
		};

		let keys = std::iter::once((&state.owner, " (owner)"))
			.chain(members.iter().map(|member| (member, "")));

		for (key, role) in keys {
			match labels.get(key) {
				Some(label) => println!("{label}: {key}{role}"),
				None => println!("{key}{role}"),
			}
		}

		Ok(())
	}
}

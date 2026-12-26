use clap::Args;
use pesde::registry::*;

use crate::cli::ui::CommandContext;
use crate::cli::ui::signature::SignatureSourceArgs;

#[derive(Debug, Args)]
pub struct KeyLockArgs {
	/// Permanently lock the old key
	///
	/// Must not own or be a member of any other scope. This operation is irreversible and will unlink the key from your contact information
	#[arg(long)]
	lock_old_key: bool,
}

impl KeyLockArgs {
	pub fn warn(&self) {
		if self.lock_old_key {
			eprintln!(
				"the old key will be **permanently** locked and unlinked from your contact information"
			);
		}
	}

	pub async fn sign(
		&self,
		ctx: &CommandContext,
		source: &SignatureSourceArgs,
		entry: &Signed<UserScopeOp>,
	) -> anyhow::Result<Option<Signed<LockKey>>> {
		if !self.lock_old_key {
			return Ok(None);
		}

		let body = &entry.inner().body;
		let request = LockKey {
			signer: body.signer().clone(),
			entry: CurrentHash::digest(body.canonical_bytes()),
		};

		source.signed(ctx, request).await.map(Some)
	}
}

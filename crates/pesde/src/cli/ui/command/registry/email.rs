use clap::Args;
use clap::Subcommand;
use pesde::bounded::BoundedStr;
use pesde::jiff::Timestamp;
use pesde::registry::*;

use crate::cli::ui::command::registry::RegistryCommandContext;
use crate::cli::ui::public_key::UserInputPublicKey;
use crate::cli::ui::signature::SignatureSourceArgs;

/// Manages your contact email
///
/// Used only for communication with the registry and not shared with other users
#[derive(Debug, Args)]
pub struct EmailCommand {
	/// The public key to use for signing the request. If not specified, the default key associated with the registry will be used
	#[arg(long)]
	public_key: Option<UserInputPublicKey>,

	#[command(flatten)]
	source: SignatureSourceArgs,

	#[command(subcommand)]
	subcommand: EmailSubcommand,
}

#[derive(Debug, Subcommand)]
enum EmailSubcommand {
	/// Shows your contact email
	Show,

	/// Sets your contact email
	Set {
		/// The email to set or empty to unset
		email: BoundedStr<MAX_EMAIL_LEN>,
	},
}

impl EmailCommand {
	pub async fn run(self, ctx: RegistryCommandContext) -> anyhow::Result<()> {
		let signer = ctx.signing_key(self.public_key.as_ref()).await?;

		match self.subcommand {
			EmailSubcommand::Show => {
				let request = self
					.source
					.signed(
						&ctx,
						ReadEmail {
							signer,
							requested_at: Timestamp::now(),
						},
					)
					.await?;
				let response = ctx.client().email(&request).await?;

				if response.email.is_empty() {
					println!("email: not set");
				} else {
					println!("email: {}", response.email);
				}
				if !response.pending_email.is_empty() {
					println!("awaiting verification: {}", response.pending_email);
				}
			}
			EmailSubcommand::Set { email } => {
				let request = self
					.source
					.signed(
						&ctx,
						SetEmail {
							signer,
							requested_at: Timestamp::now(),
							email,
						},
					)
					.await?;
				ctx.client().set_email(&request).await?;

				println!("email updated");
			}
		}

		Ok(())
	}
}

use std::str::FromStr;

use anyhow::Context as _;
use pesde::signature::__private::key_data_to_public_key;
use pesde::signature::PublicKey;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserInputPublicKey {
	pub key: PublicKey,
	pub was_external_format: bool,
}

impl FromStr for UserInputPublicKey {
	type Err = anyhow::Error;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		if s.starts_with("ssh-") {
			use ssh_key::PublicKey as SshKey;

			let key = SshKey::from_str(s)?;

			Ok(Self {
				key: key_data_to_public_key(key.key_data()).context("unsupported key algorithm")?,
				was_external_format: true,
			})
		} else if let Ok(key) = PublicKey::from_str(s) {
			Ok(Self {
				key,
				was_external_format: false,
			})
		} else {
			anyhow::bail!("invalid public key format")
		}
	}
}

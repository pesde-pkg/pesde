use std::str::FromStr;

use anyhow::Context as _;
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
			use ssh_key::public::KeyData;
			let key = SshKey::from_str(s)?;

			let (kind, data) = match key.key_data() {
				#[expect(unused, clippy::todo)]
				KeyData::MlDsa87P384(data) => todo!("ssh_key doesn't expose bytes as of time of writing"),
				KeyData::MlDsa44Ed25519(data) => (
					pesde::signature::PublicKeyAlgorithm::MlDsa44Ed25519,
					data.to_bytes(),
				),
				_ => anyhow::bail!("unsupported key algorithm"),
			};

			Ok(Self {
				key: PublicKey::new(kind, data).context("produced invalid key")?,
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

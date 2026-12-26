use std::io::Write;

use serde::Deserialize;
use serde::Serialize;

use crate::bounded::BoundedStr;
use crate::registry::Canonical;
use crate::registry::CurrentHash;
use crate::registry::Signable;
use crate::signature::PublicKey;

pub const MAX_EMAIL_LEN: usize = 254;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetEmail {
	pub signer: PublicKey,
	pub requested_at: jiff::Timestamp,
	pub email: BoundedStr<MAX_EMAIL_LEN>,
}

impl crate::sealed::Sealed for SetEmail {}
impl Canonical for SetEmail {
	fn write_canonical_to(&self, writer: &mut impl Write) -> std::io::Result<()> {
		cbor_core::map! {
			"tag" => "set_email",
			"signer" => self.signer.to_string(),
			"requested_at" => self.requested_at.to_string(),
			"email" => self.email.to_string(),
		}
		.write_to(writer)
	}
}

impl Signable for SetEmail {
	fn signer(&self) -> &PublicKey {
		&self.signer
	}

	fn signing_bytes(&self) -> Vec<u8> {
		self.canonical_bytes()
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadEmail {
	pub signer: PublicKey,
	pub requested_at: jiff::Timestamp,
}

impl crate::sealed::Sealed for ReadEmail {}
impl Canonical for ReadEmail {
	fn write_canonical_to(&self, writer: &mut impl Write) -> std::io::Result<()> {
		cbor_core::map! {
			"tag" => "read_email",
			"signer" => self.signer.to_string(),
			"requested_at" => self.requested_at.to_string(),
		}
		.write_to(writer)
	}
}

impl Signable for ReadEmail {
	fn signer(&self) -> &PublicKey {
		&self.signer
	}

	fn signing_bytes(&self) -> Vec<u8> {
		self.canonical_bytes()
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailResponse {
	pub email: Box<str>,
	pub pending_email: Box<str>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyEmail {
	pub token: Box<str>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockKey {
	pub signer: PublicKey,
	pub entry: CurrentHash,
}

impl crate::sealed::Sealed for LockKey {}
impl Canonical for LockKey {
	fn write_canonical_to(&self, writer: &mut impl Write) -> std::io::Result<()> {
		cbor_core::map! {
			"tag" => "lock_key",
			"signer" => self.signer.to_string(),
			"entry" => self.entry.0,
		}
		.write_to(writer)
	}
}

impl Signable for LockKey {
	fn signer(&self) -> &PublicKey {
		&self.signer
	}

	fn signing_bytes(&self) -> Vec<u8> {
		self.canonical_bytes()
	}
}

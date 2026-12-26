use std::io::Write;

use serde::Deserialize;
use serde::Serialize;

use crate::bounded::BoundedStr;
use crate::registry::Canonical;
use crate::registry::ScopeId;
use crate::registry::Signable;
use crate::signature::PublicKey;

pub const MAX_LABEL_LEN: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetLabel {
	pub signer: PublicKey,
	pub requested_at: jiff::Timestamp,
	pub scope_id: ScopeId,
	pub key: PublicKey,
	pub label: BoundedStr<MAX_LABEL_LEN>,
}

impl crate::sealed::Sealed for SetLabel {}
impl Canonical for SetLabel {
	fn write_canonical_to(&self, writer: &mut impl Write) -> std::io::Result<()> {
		cbor_core::map! {
			"tag" => "set_label",
			"signer" => self.signer.to_string(),
			"requested_at" => self.requested_at.to_string(),
			"scope_id" => self.scope_id.hash().0,
			"key" => self.key.to_string(),
			"label" => &**self.label,
		}
		.write_to(writer)
	}
}

impl Signable for SetLabel {
	fn signer(&self) -> &PublicKey {
		&self.signer
	}

	fn signing_bytes(&self) -> Vec<u8> {
		self.canonical_bytes()
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadLabels {
	pub signer: PublicKey,
	pub requested_at: jiff::Timestamp,
	pub scope_id: ScopeId,
}

impl crate::sealed::Sealed for ReadLabels {}
impl Canonical for ReadLabels {
	fn write_canonical_to(&self, writer: &mut impl Write) -> std::io::Result<()> {
		cbor_core::map! {
			"tag" => "read_labels",
			"signer" => self.signer.to_string(),
			"requested_at" => self.requested_at.to_string(),
			"scope_id" => self.scope_id.hash().0,
		}
		.write_to(writer)
	}
}

impl Signable for ReadLabels {
	fn signer(&self) -> &PublicKey {
		&self.signer
	}

	fn signing_bytes(&self) -> Vec<u8> {
		self.canonical_bytes()
	}
}

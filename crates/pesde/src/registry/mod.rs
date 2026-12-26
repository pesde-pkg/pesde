//! Data models for the registry

use std::collections::HashMap;
use std::collections::HashSet;
use std::convert::Infallible;
use std::fmt::Display;
use std::io::Write;
use std::str::FromStr;
use std::sync::Arc;

use merkle_bplustree::TreeConfig;
use merkle_bplustree::hasher::Hasher;
use merkleberg::Merge;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::__private::ser_display_deser_fromstr;
use crate::hash::Blake3Hash;
use crate::hash::Hash;
use crate::signature::PublicKey;
use crate::signature::PublicKeyAlgorithm;
use crate::signature::Signature;
use crate::signature::SignatureKind;

mod ops;
pub use ops::*;
mod response;
pub use response::*;
mod version;
pub use version::*;
mod scope;
pub use scope::*;
mod key;
pub use key::*;
mod label;
pub use label::*;
pub mod manifest;

#[derive(Debug, Serialize, Deserialize)]
pub struct ApiConfig {
	/// Inclusive range of API versions supported by this registry.
	pub api_versions: [usize; 2],
	/// The public key algorithms that are allowed to sign requests to this registry using which signature kinds.
	pub allowed_identities: HashMap<PublicKeyAlgorithm, HashSet<SignatureKind>>,
}

impl ApiConfig {
	#[must_use]
	pub fn accepts_signed(&self, signed: &UnvalidatedSigned<impl Signable>) -> bool {
		self.allowed_identities
			.get(&signed.body.signer().algorithm())
			.is_some_and(|kinds| kinds.contains(&signed.sig.kind()))
	}

	#[must_use]
	pub fn accepts_consent(&self, consent: &Consent<impl Tagged>) -> bool {
		self.allowed_identities
			.get(&consent.consenter().algorithm())
			.is_some_and(|kinds| kinds.contains(&consent.inner().sig.kind()))
	}
}

/// A tagged object
pub trait Tagged: crate::sealed::Sealed {
	/// The tag of this value
	const TAG: &'static str;
}

/// An object with a canonical representation
pub trait Canonical: crate::sealed::Sealed {
	/// Writes the canonical representation of this value to the given writer
	fn write_canonical_to(&self, writer: &mut impl Write) -> std::io::Result<()>;

	/// The canonical representation as bytes
	#[must_use]
	fn canonical_bytes(&self) -> Vec<u8> {
		let mut bytes = Vec::new();
		self.write_canonical_to(&mut bytes).unwrap();
		bytes
	}
}

/// An object that can be signed & carries its own signing key
pub trait Signable {
	/// The key that should sign this
	fn signer(&self) -> &PublicKey;

	/// The exact bytes the signature covers
	fn signing_bytes(&self) -> Vec<u8>;
}

/// An unvalidated record carrying a signature and a signer
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnvalidatedSigned<T> {
	/// The signature
	pub sig: Signature,
	/// The body
	#[serde(flatten)]
	pub body: T,
}

/// The signature didn't match what was expected
#[derive(Debug, Error)]
#[error("invalid signature")]
pub struct BadSignature;

/// A validated wrapper over [UnvalidatedSigned], allowing construction only if it's legal
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Signed<T: Signable>(UnvalidatedSigned<T>);
impl<T: Signable> crate::sealed::Sealed for Signed<T> {}

impl<T: Signable> Signed<T> {
	/// Validates the passed in [UnvalidatedSigned] and returns Some if it's valid
	pub fn new(input: UnvalidatedSigned<T>) -> Result<Self, BadSignature> {
		if !input
			.sig
			.verify(input.body.signer(), &input.body.signing_bytes())
		{
			return Err(BadSignature);
		}

		Ok(Self(input))
	}

	/// Returns a reference to the underlying [UnvalidatedSigned]
	pub fn inner(&self) -> &UnvalidatedSigned<T> {
		&self.0
	}

	/// Returns the underlying [UnvalidatedSigned]
	pub fn into_inner(self) -> UnvalidatedSigned<T> {
		self.0
	}
}

impl<'de, T: Signable + Deserialize<'de>> Deserialize<'de> for Signed<T> {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		Self::new(UnvalidatedSigned::deserialize(deserializer)?).map_err(serde::de::Error::custom)
	}
}

impl<T: Signable + Canonical> Canonical for Signed<T> {
	fn write_canonical_to(&self, writer: &mut impl Write) -> std::io::Result<()> {
		cbor_core::map! {
			"sig" => self.inner().sig.to_string(),
			"body" => self.inner().body.canonical_bytes(),
		}
		.write_to(writer)
	}
}

/// Things that can be an [Entry]'s payload
pub trait EntryPayload: Canonical {}

/// An entry in a log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry<T: EntryPayload> {
	/// The index of this entry in its log.
	pub index: u64,
	/// The time of publishing of this entry.
	///
	/// This value is server authoritative because of time sync issues a client provided value would pose.
	pub published_at: jiff::Timestamp,
	/// The payload of this entry.
	pub payload: T,
}
impl<T: EntryPayload> crate::sealed::Sealed for Entry<T> {}
impl<T: EntryPayload> Canonical for Entry<T> {
	fn write_canonical_to(&self, writer: &mut impl Write) -> std::io::Result<()> {
		cbor_core::map! {
			"index" => self.index,
			"published_at" => self.published_at.to_string(),
			"payload" => self.payload.canonical_bytes(),
		}
		.write_to(writer)
	}
}

impl<T: EntryPayload> Entry<T> {
	/// Returns the leaf hash of this entry, which is the expected format for `prev_hash` fields.
	#[must_use]
	pub fn hash(&self) -> CurrentHash {
		CurrentMerkleHasher::leaf_hash(&self.canonical_bytes()).unwrap()
	}
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PostScopeEntry {
	#[serde(flatten)]
	pub entry: Signed<UserScopeOp>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub lock: Option<Signed<LockKey>>,
}

/// A tree operation, used by the tree transition endpoint
#[derive(Debug, Serialize, Deserialize)]
#[serde(
	tag = "kind",
	bound(
		serialize = "T::Key: Serialize, T::Value: Serialize",
		deserialize = "T::Key: serde::Deserialize<'de>, T::Value: serde::Deserialize<'de>"
	)
)]
pub enum TreeOperation<T: TreeConfig>
where
	T::Key: std::fmt::Debug,
	T::Value: std::fmt::Debug,
	T::Hasher: Hasher<T::Key, T::Value, Output = CurrentHash>,
{
	/// An entry is to be modified
	Modify {
		/// The entry key
		key: T::Key,
		/// The entry value
		value: T::Value,
	},
	/// An entry is to be removed
	Remove {
		/// The entry key
		key: T::Key,
	},
}

/// The current hash used by the registry
pub type CurrentHash = Blake3Hash;

/// The [Merge] and [Hasher] implementation using the [CurrentHash]
#[derive(Debug)]
pub struct CurrentMerkleHasher;

impl Merge for CurrentMerkleHasher {
	type Item = CurrentHash;
	type Error = Infallible;

	fn leaf_hash(data: &[u8]) -> Result<Self::Item, Self::Error> {
		let mut hasher = CurrentHash::hasher();
		hasher.update(&[0x00]);
		hasher.update(data);
		Ok(hasher.finalize())
	}

	fn merge_pos(
		pos: u64,
		left: &Self::Item,
		right: &Self::Item,
	) -> Result<Self::Item, Self::Error> {
		let mut hasher = CurrentHash::hasher();
		hasher.update(&[0x01]);
		hasher.update(&pos.to_be_bytes());
		hasher.update(left.0.as_ref());
		hasher.update(right.0.as_ref());
		Ok(hasher.finalize())
	}
}

impl<K: Canonical, V: Canonical> Hasher<K, V> for CurrentMerkleHasher {
	type Output = CurrentHash;

	fn empty_hash() -> Self::Output {
		let mut hasher = CurrentHash::hasher();
		hasher.update(&[0x10]);
		hasher.finalize()
	}

	fn hash_key(key: &K) -> Self::Output {
		let mut hasher = CurrentHash::hasher();
		hasher.update(&[0x11]);
		key.write_canonical_to(&mut hasher).unwrap();
		hasher.finalize()
	}

	fn hash_value(value: &V) -> Self::Output {
		let mut hasher = CurrentHash::hasher();
		hasher.update(&[0x12]);
		value.write_canonical_to(&mut hasher).unwrap();
		hasher.finalize()
	}

	fn hash_slot(key: &K, child: &Self::Output) -> Self::Output {
		let mut hasher = CurrentHash::hasher();
		hasher.update(&[0x13]);
		key.write_canonical_to(&mut hasher).unwrap();
		hasher.update(child.0.as_ref());
		hasher.finalize()
	}

	fn merge_hashes(a: &Self::Output, b: &Self::Output) -> Self::Output {
		let mut hasher = CurrentHash::hasher();
		hasher.update(a.0.as_ref());
		hasher.update(b.0.as_ref());
		hasher.finalize()
	}

	fn hash_leaf(entry_count: usize, merkle_root: &Self::Output) -> Self::Output {
		let mut hasher = CurrentHash::hasher();
		hasher.update(&[0x14]);
		hasher.update(&(entry_count as u64).to_be_bytes());
		hasher.update(merkle_root.0.as_ref());
		hasher.finalize()
	}

	fn hash_internal(child_count: usize, slots_root: &Self::Output) -> Self::Output {
		let mut hasher = CurrentHash::hasher();
		hasher.update(&[0x15]);
		hasher.update(&(child_count as u64).to_be_bytes());
		hasher.update(slots_root.0.as_ref());
		hasher.finalize()
	}
}

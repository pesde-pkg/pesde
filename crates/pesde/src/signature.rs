//! Signatures and public keys

use std::fmt::Display;
use std::str::FromStr;
use std::sync::Arc;

use thiserror::Error;

use crate::__private::ser_display_deser_fromstr;

/// A public key algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum PublicKeyAlgorithm {
	/// ML-DSA-87/P-384 hybrid.
	MlDsa87P384,
	/// ML-DSA-44/Ed25519 hybrid. While the NSA stopped recommending curves below P-384, the PQ part is why this algorithm is
	/// allowed in this project at all. The other part of the reason is the fact it's much more widely supported than the
	/// ML-DSA-87/P-384 hybrid, which should be preferred if supported.
	MlDsa44Ed25519,
}
ser_display_deser_fromstr!(PublicKeyAlgorithm);

impl PublicKeyAlgorithm {
	/// Returns the size of the key data in bytes.
	#[must_use]
	const fn size(self) -> usize {
		match self {
			// RFC 10073 styled encoding
			Self::MlDsa87P384 => 2592 + 97,
			Self::MlDsa44Ed25519 => 1312 + 32,
		}
	}
}

impl Display for PublicKeyAlgorithm {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::MlDsa87P384 => write!(f, "mldsa87_p384"),
			Self::MlDsa44Ed25519 => write!(f, "mldsa44_ed25519"),
		}
	}
}

impl FromStr for PublicKeyAlgorithm {
	type Err = PublicKeyAlgorithmParseError;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"mldsa87_p384" => Ok(Self::MlDsa87P384),
			"mldsa44_ed25519" => Ok(Self::MlDsa44Ed25519),
			_ => Err(PublicKeyAlgorithmParseError::UnknownKeyKind(s.into())),
		}
	}
}

/// A public key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PublicKey {
	algorithm: PublicKeyAlgorithm,
	data: Arc<[u8]>,
}
ser_display_deser_fromstr!(PublicKey);

impl Display for PublicKey {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"{}:{}",
			self.algorithm,
			fast32::base64::RFC4648_NOPAD.encode(&self.data)
		)
	}
}

impl FromStr for PublicKey {
	type Err = PublicKeyParseError;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		let (algorithm, key) = s
			.split_once(':')
			.ok_or(PublicKeyParseError::InvalidFormat)?;

		let algorithm: PublicKeyAlgorithm = algorithm.parse()?;
		let mut data = Vec::new();
		data.reserve_exact(algorithm.size());
		fast32::base64::RFC4648_NOPAD.decode_into(key.as_bytes(), &mut data)?;

		Self::new(algorithm, data).ok_or(PublicKeyParseError::InvalidFormat)
	}
}

impl PublicKey {
	/// Constructs a new public key.
	#[must_use]
	pub fn new(algorithm: PublicKeyAlgorithm, data: impl Into<Arc<[u8]>>) -> Option<Self> {
		let data = data.into();
		if data.len() != algorithm.size() {
			return None;
		}

		Some(Self { algorithm, data })
	}

	/// Returns the algorithm of key.
	#[must_use]
	pub fn algorithm(&self) -> PublicKeyAlgorithm {
		self.algorithm
	}

	/// Returns the raw key data.
	#[must_use]
	pub fn data(&self) -> &[u8] {
		&self.data
	}
}

/// A signature kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SignatureKind {
	/// A signature over the SSHSIG of the message, using the namespace [Signature::SSH_NAMESPACE] and SHA512 as the hash algorithm.
	Ssh,
}
ser_display_deser_fromstr!(SignatureKind);

impl Display for SignatureKind {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Ssh => write!(f, "ssh"),
		}
	}
}

impl FromStr for SignatureKind {
	type Err = SignatureKindParseError;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"ssh" => Ok(Self::Ssh),
			_ => Err(SignatureKindParseError::UnknownSignatureKind(s.into())),
		}
	}
}

/// A signature
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Signature {
	kind: SignatureKind,
	data: Arc<[u8]>,
}
ser_display_deser_fromstr!(Signature);

impl Display for Signature {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"{}:{}",
			self.kind,
			fast32::base64::RFC4648_NOPAD.encode(&self.data)
		)
	}
}

impl FromStr for Signature {
	type Err = SignatureParseError;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		let (kind, signature) = s
			.split_once(':')
			.ok_or(SignatureParseError::InvalidFormat)?;

		let kind: SignatureKind = kind.parse()?;
		let data = fast32::base64::RFC4648_NOPAD.decode(signature.as_bytes())?;

		Ok(Self::new(kind, data))
	}
}

impl Signature {
	/// The namespace used for SSH signatures
	pub const SSH_NAMESPACE: &str = "pesde signature";

	/// Constructs a new signature
	#[must_use]
	pub fn new(kind: SignatureKind, data: impl Into<Arc<[u8]>>) -> Self {
		Self {
			kind,
			data: data.into(),
		}
	}

	/// Returns the kind of signature
	#[must_use]
	pub fn kind(&self) -> SignatureKind {
		self.kind
	}

	/// Returns the data
	#[must_use]
	pub fn data(&self) -> &[u8] {
		&self.data
	}

	/// Verifies the signature
	/// Information about the validity of data (e.g. formats) is not important to this crate, so they are silently ignored by returning false on invalid data
	#[must_use]
	pub fn verify(&self, public_key: &PublicKey, msg: &[u8]) -> bool {
		match self.kind {
			SignatureKind::Ssh => {
				use __private::PublicKeyExt as _;
				use signature::Verifier as _;

				let Some(key_data) = public_key.as_key_data() else {
					return false;
				};

				let Ok(signature) = ssh_key::Signature::new(key_data.algorithm(), &*self.data)
				else {
					return false;
				};

				let Ok(signed_data) = ssh_key::SshSig::signed_data(
					Self::SSH_NAMESPACE,
					ssh_key::HashAlg::Sha512,
					msg,
				) else {
					return false;
				};

				key_data.verify(&signed_data, &signature).is_ok()
			}
		}
	}
}

/// Errors which can occur when parsing a public key algorithm.
#[derive(Debug, Error)]
pub enum PublicKeyAlgorithmParseError {
	/// The algorithm is in an invalid format.
	#[error("invalid public key algorithm format")]
	InvalidFormat,

	/// The algorithm is unknown.
	#[error("unknown public key algorithm `{0}`")]
	UnknownKeyKind(Box<str>),
}

/// Errors which can occur when parsing a public key.
#[derive(Debug, Error)]
pub enum PublicKeyParseError {
	/// The public key is in an invalid format.
	#[error("invalid public key format")]
	InvalidFormat,

	/// The public key algorithm is not valid.
	#[error("invalid public key algorithm")]
	InvalidAlgorithm(#[from] PublicKeyAlgorithmParseError),

	/// The key data is not valid base64
	#[error("invalid base64 in public key data")]
	InvalidBase64(#[from] fast32::DecodeError),
}

/// Errors which can occur when parsing a signature kind.
#[derive(Debug, Error)]
pub enum SignatureKindParseError {
	/// The signature kind is in an invalid format.
	#[error("invalid signature kind format")]
	InvalidFormat,

	/// The signature kind is unknown.
	#[error("unknown signature kind `{0}`")]
	UnknownSignatureKind(Box<str>),
}

/// Errors which can occur when parsing a signature.
#[derive(Debug, Error)]
pub enum SignatureParseError {
	/// The signature is in an invalid format.
	#[error("invalid signature format")]
	InvalidFormat,

	/// The signature kind is not valid.
	#[error("invalid signature kind")]
	InvalidSignatureKind(#[from] SignatureKindParseError),

	/// The signature is not valid base64.
	#[error("invalid base64 in signature data")]
	InvalidBase64(#[from] fast32::DecodeError),
}

#[doc(hidden)]
pub mod __private {
	use super::*;

	pub trait PublicKeyExt {
		fn as_key_data(&self) -> Option<ssh_key::public::KeyData>;
	}

	impl PublicKeyExt for PublicKey {
		fn as_key_data(&self) -> Option<ssh_key::public::KeyData> {
			use ssh_key::encoding::Decode as _;
			use ssh_key::encoding::Reader as _;

			match self.algorithm() {
				PublicKeyAlgorithm::MlDsa87P384 => {
					let (mldsa, p384) = self.data().split_at(2592);

					// ssh-key doesn't expose a constructor, so a hacky way to use the Decode impl it is
					let mut encoded = [0; ssh_key::public::MlDsa87P384PublicKey::BYTE_SIZE + 4];
					encoded[0..4].copy_from_slice(
						&(ssh_key::public::MlDsa87P384PublicKey::BYTE_SIZE as u32).to_be_bytes(),
					);
					encoded[4..2592 + 4].copy_from_slice(mldsa);
					encoded[2592 + 4..2592 + 4 + 4].copy_from_slice(&97u32.to_be_bytes());
					encoded[2592 + 4 + 4..].copy_from_slice(p384);

					Some(ssh_key::public::KeyData::MlDsa87P384(
						ssh_key::public::MlDsa87P384PublicKey::decode(
							&mut (encoded.into_decoder().ok()?),
						)
						.ok()?,
					))
				}
				PublicKeyAlgorithm::MlDsa44Ed25519 => self
					.data()
					.try_into()
					.map(ssh_key::public::KeyData::MlDsa44Ed25519)
					.ok(),
			}
		}
	}

	#[must_use]
	pub fn key_data_to_public_key(key_data: &ssh_key::public::KeyData) -> Option<PublicKey> {
		match key_data {
			ssh_key::public::KeyData::MlDsa87P384(key) => {
				let mut data = [0; 2592 + 97];
				data[0..2592].copy_from_slice(key.mldsa());
				data[2592..].copy_from_slice(key.p384().as_bytes());
				PublicKey::new(PublicKeyAlgorithm::MlDsa87P384, data)
			}
			ssh_key::public::KeyData::MlDsa44Ed25519(key) => {
				PublicKey::new(PublicKeyAlgorithm::MlDsa44Ed25519, key.to_bytes())
			}
			_ => None,
		}
	}
}

#[cfg(test)]
mod test {
	use crate::signature::__private::PublicKeyExt as _;

	use super::*;

	const OPENSSH_1_MLDSA44_ED25519: &str = include_str!("../tests/keys/openssh/1_mldsa44_ed25519");
	const OPENSSH_1_MLDSA44_ED25519_PUB: &str =
		include_str!("../tests/keys/openssh/1_mldsa44_ed25519.pub");

	const OPENSSH_1_MLDSA87_P384: &str = include_str!("../tests/keys/openssh/1_mldsa87_p384");
	const OPENSSH_1_MLDSA87_P384_PUB: &str =
		include_str!("../tests/keys/openssh/1_mldsa87_p384.pub");

	#[test]
	fn test_public_key_parse() {
		for (prv_key, pub_key, algorithm) in [
			(
				OPENSSH_1_MLDSA44_ED25519,
				OPENSSH_1_MLDSA44_ED25519_PUB,
				PublicKeyAlgorithm::MlDsa44Ed25519,
			),
			(
				OPENSSH_1_MLDSA87_P384,
				OPENSSH_1_MLDSA87_P384_PUB,
				PublicKeyAlgorithm::MlDsa87P384,
			),
		] {
			let prv_key = ssh_key::PrivateKey::from_openssh(prv_key).unwrap();
			let pub_key = ssh_key::PublicKey::from_openssh(pub_key).unwrap();

			let pesde_key =
				super::__private::key_data_to_public_key(prv_key.public_key().key_data()).unwrap();

			assert_eq!(pesde_key.algorithm(), algorithm);
			assert_eq!(
				pesde_key,
				super::__private::key_data_to_public_key(pub_key.key_data()).unwrap()
			);
			assert_eq!(pesde_key.as_key_data().as_ref(), Some(pub_key.key_data()));

			assert_eq!(
				PublicKey::from_str(&pesde_key.to_string()).ok().as_ref(),
				Some(&pesde_key)
			);
		}
	}
}

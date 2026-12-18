use pesde::hash::Blake3Hash;
use pesde::hash::HashAlgorithm;
use pesde::registry::VersionYankState;
use pesde::signature::PublicKeyAlgorithm;
use pesde::signature::SignatureKind;
use sqlx::Decode;
use sqlx::Encode;
use sqlx::Postgres;
use sqlx::Type;
use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::PgArgumentBuffer;
use sqlx::postgres::PgHasArrayType;
use sqlx::postgres::PgTypeInfo;
use sqlx::postgres::PgValueRef;

pub(crate) trait PgRepr: Sized {
	fn type_info() -> PgTypeInfo;
	fn array_type_info() -> PgTypeInfo;
	fn encode(&self, buf: &mut PgArgumentBuffer);
	fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError>;
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Pg<T>(pub(crate) T);

impl<T: PgRepr> Type<Postgres> for Pg<T> {
	fn type_info() -> PgTypeInfo {
		T::type_info()
	}
}

impl<T: PgRepr> PgHasArrayType for Pg<T> {
	fn array_type_info() -> PgTypeInfo {
		T::array_type_info()
	}
}

impl<T: PgRepr> Encode<'_, Postgres> for Pg<T> {
	fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
		self.0.encode(buf);
		Ok(IsNull::No)
	}
}

impl<'r, T: PgRepr> Decode<'r, Postgres> for Pg<T> {
	fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
		T::decode(value).map(Self)
	}
}

impl PgRepr for Blake3Hash {
	fn type_info() -> PgTypeInfo {
		<Vec<u8> as Type<Postgres>>::type_info()
	}

	fn array_type_info() -> PgTypeInfo {
		<Vec<u8> as PgHasArrayType>::array_type_info()
	}

	fn encode(&self, buf: &mut PgArgumentBuffer) {
		buf.extend_from_slice(&self.0);
	}

	fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError> {
		Ok(Self::new(<&[u8] as Decode<Postgres>>::decode(value)?)?)
	}
}

macro_rules! text_repr {
	($($ty:ty => $name:expr),+) => {
		$(
			impl PgRepr for $ty {
				fn type_info() -> PgTypeInfo {
					PgTypeInfo::with_name($name)
				}

				fn array_type_info() -> PgTypeInfo {
					PgTypeInfo::array_of($name)
				}

				fn encode(&self, buf: &mut PgArgumentBuffer) {
					buf.extend_from_slice(self.to_string().as_bytes());
				}

				fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError> {
					Ok(<&str as Decode<Postgres>>::decode(value)?.parse()?)
				}
			}
		)+
	};
}

text_repr! {
	HashAlgorithm => "hash_algorithm",
	PublicKeyAlgorithm => "public_key_algorithm",
	SignatureKind => "signature_kind",
	VersionYankState => "version_yank_state"
}

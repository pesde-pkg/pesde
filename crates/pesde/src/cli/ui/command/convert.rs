use std::io::Write as _;

use clap::Args;
use clap::ValueEnum;

/// Converts encoded bytes from one format to another
///
/// Narrow in use cases, but particularly useful for e.g. hashes that are in the unconventional base32 format
#[derive(Debug, Args)]
pub struct ConvertCommand {
	/// The encoded bytes to convert
	encoded: String,

	/// The format to convert from
	#[arg(short, long, value_enum, default_value_t = Format::Base32Crockford)]
	from: Format,

	/// The format to convert to
	format: Format,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
enum Format {
	Base32Crockford,
	Base32,
	Base64,
	Base64UrlSafe,
	Hex,
	Raw,
}

impl ConvertCommand {
	pub fn run(self) -> anyhow::Result<()> {
		let bytes = match self.from {
			Format::Base32Crockford => fast32::base32::CROCKFORD.decode(self.encoded.as_bytes())?,
			Format::Base32 => fast32::base32::RFC4648.decode(self.encoded.as_bytes())?,
			Format::Base64 => fast32::base64::RFC4648_NOPAD.decode(self.encoded.as_bytes())?,
			Format::Base64UrlSafe => {
				fast32::base64::RFC4648_URL_NOPAD.decode(self.encoded.as_bytes())?
			}
			Format::Hex => faster_hex::hex_decode_vec(self.encoded.as_bytes())?,
			Format::Raw => self.encoded.into_bytes(),
		};

		let stdout = std::io::stdout();
		let mut stdout = stdout.lock();

		match self.format {
			Format::Base32Crockford => {
				stdout.write_all(fast32::base32::CROCKFORD.encode(&bytes).as_bytes())?;
			}
			Format::Base32 => {
				stdout.write_all(fast32::base32::RFC4648.encode(&bytes).as_bytes())?;
			}
			Format::Base64 => {
				stdout.write_all(fast32::base64::RFC4648_NOPAD.encode(&bytes).as_bytes())?;
			}
			Format::Base64UrlSafe => {
				stdout.write_all(fast32::base64::RFC4648_URL_NOPAD.encode(&bytes).as_bytes())?;
			}
			Format::Hex => stdout.write_all(faster_hex::hex_string(&bytes).as_bytes())?,
			Format::Raw => stdout.write_all(&bytes)?,
		}

		Ok(())
	}
}

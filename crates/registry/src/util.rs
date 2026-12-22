use fs_err::tokio as fs;
use std::env::VarError;
use std::fmt::Display;
use std::str::FromStr;

pub struct Env {
	name: &'static str,
}

impl Env {
	pub fn new(name: &'static str) -> Self {
		Self { name }
	}

	pub async fn try_get(&self) -> Option<String> {
		match std::env::var(self.name) {
			Ok(result) => return Some(result),
			Err(VarError::NotPresent) => {}
			Err(e) => panic!("error reading `{}`: {e}", self.name),
		}

		let file_path = match std::env::var(format!("{}_FILE", self.name)) {
			Ok(result) => result,
			Err(VarError::NotPresent) => return None,
			Err(e) => panic!("error reading `{}_FILE`: {e}", self.name),
		};

		match fs::read_to_string(file_path).await {
			Ok(result) => Some(result.trim().to_string()),
			Err(e) => panic!("error reading `{}_FILE`: {e}", self.name),
		}
	}

	pub async fn try_parse<T>(&self) -> Option<T>
	where
		T: FromStr,
		<T as FromStr>::Err: Display,
	{
		match self.try_get().await.map(|result| result.parse()) {
			Some(Ok(result)) => Some(result),
			Some(Err(e)) => panic!("error parsing `{}`: {e}", self.name),
			None => None,
		}
	}

	pub async fn get(&self) -> String {
		match self.try_get().await {
			Some(result) => result,
			None => panic!(
				"{name} or {name}_FILE is required, but is not set",
				name = self.name
			),
		}
	}

	// bools are handled specially because of how ambiguous they are
	// the common values are accepted and a strict error is thrown for anything else
	pub async fn try_parse_bool(&self) -> Option<bool> {
		self.try_get()
			.await
			.map(|value| match value.to_ascii_lowercase().as_str() {
				"true" | "1" | "yes" => true,
				"false" | "0" | "no" => false,
				_ => panic!(
					"{name} must be a boolean (true/false, 1/0, yes/no), but was `{value}`",
					name = self.name
				),
			})
	}
}

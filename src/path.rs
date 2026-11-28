//! Safe paths.

use std::{fmt::Display, ops::Deref, path::Path};

use relative_path::{RelativePath, RelativePathBuf};
use serde::{Deserialize, Serialize};

pub use relative_path;

/// A wrapper around `relative_path::RelativePath` that ensures the path is local,
/// i.e. it does not go outside of its logical root (amount of `..` <= amount of path segments).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(with = "std::path::PathBuf"))]
pub struct LocalRelativePath(Box<RelativePath>);

impl LocalRelativePath {
	/// Creates a new `LocalRelativePath` from a `relative_path::RelativePath`.
	/// Returns `None` if the path is not local.
	pub fn new(path: impl AsRef<RelativePath>) -> Option<Self> {
		path.as_ref()
			.components()
			.try_fold(RelativePathBuf::new(), |mut acc, c| match c {
				relative_path::Component::CurDir => Some(acc),
				relative_path::Component::ParentDir => acc.pop().then_some(acc),
				relative_path::Component::Normal(s) => {
					// windows cross-platform support: treat backslashes as path separators
					for ct in s.split('\\') {
						if ct == ".." {
							if !acc.pop() {
								return None;
							}
						} else if ct != "." && !ct.is_empty() {
							acc.push(ct);
						}
					}

					Some(acc)
				}
			})
			.map(|b| Self(b.into()))
	}

	/// Like [relative_path::RelativePathBuf::from_path], but also checks for our invariants.
	pub fn from_path(path: impl AsRef<Path>) -> Option<Self> {
		let Ok(buf) = relative_path::RelativePathBuf::from_path(path) else {
			return None;
		};

		Self::new(buf)
	}

	/// Consumes Self and returns the inner [`Box<RelativePath>`].
	#[must_use]
	pub fn into_inner(self) -> Box<RelativePath> {
		self.0
	}
}

impl Deref for LocalRelativePath {
	type Target = RelativePath;

	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

impl Display for LocalRelativePath {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.0.fmt(f)
	}
}

impl<'de> Deserialize<'de> for LocalRelativePath {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		let path = Box::<RelativePath>::deserialize(deserializer)?;
		LocalRelativePath::new(path)
			.ok_or_else(|| serde::de::Error::custom("path goes outside of its logical root"))
	}
}

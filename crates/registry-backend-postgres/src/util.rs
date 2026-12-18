use anyhow::Context as _;
use pesde::jiff::Timestamp;
use sqlx::types::chrono::DateTime;
use sqlx::types::chrono::Utc;

pub(crate) fn chrono_to_jiff(chrono: DateTime<Utc>) -> anyhow::Result<Timestamp> {
	Timestamp::from_microsecond(chrono.timestamp_micros()).map_err(Into::into)
}

pub(crate) fn jiff_to_chrono(jiff: Timestamp) -> anyhow::Result<DateTime<Utc>> {
	DateTime::from_timestamp_micros(jiff.as_microsecond()).context("illegal timestamp")
}

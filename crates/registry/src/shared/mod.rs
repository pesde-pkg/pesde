use pesde::jiff;

pub mod auth;
pub mod blob;
pub mod db;
pub mod error;
pub mod log;
pub mod tree;

pub fn microsecond_timestamp() -> jiff::Timestamp {
	// we store timestamps in microsecond precision, anything larger is annoying to work with and overall more trouble than it's worth
	jiff::Timestamp::now()
		.round(jiff::Unit::Microsecond)
		.expect("failed to round timestamp to microsecond precision")
}

const MAX_CLOCK_SKEW_MICROS: u64 = 5 * 60 * 1_000_000;

pub fn is_fresh(requested_at: jiff::Timestamp) -> bool {
	microsecond_timestamp()
		.as_microsecond()
		.abs_diff(requested_at.as_microsecond())
		<= MAX_CLOCK_SKEW_MICROS
}

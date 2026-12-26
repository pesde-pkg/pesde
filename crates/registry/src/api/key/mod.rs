mod error;
mod get_email;
mod post_verify_email;
mod put_email;

pub(super) fn http_v2(cfg: &mut actix_web::web::ServiceConfig) {
	cfg.service(put_email::http_v2)
		.service(post_verify_email::http_v2)
		.configure(get_email::http_v2);
}

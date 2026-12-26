use pesde::registry::ApiConfig;

mod blob;
mod key;
mod log;
mod package;
mod scope;
mod tree;

pub const VERSIONS: [usize; 2] = [2, 2];

pub fn api(cfg: &mut actix_web::web::ServiceConfig) {
	cfg.service(
		actix_web::web::scope("/api")
			.service(
				actix_web::web::scope("/v2")
					.configure(log::http_v2)
					.configure(package::http_v2)
					.configure(scope::http_v2)
					.configure(tree::http_v2)
					.configure(blob::http_v2)
					.configure(key::http_v2),
			)
			.route("", actix_web::web::get().to(api_config)),
	);
}

async fn api_config(api_config: actix_web::web::Data<ApiConfig>) -> impl actix_web::Responder {
	actix_web::web::Json(api_config)
}

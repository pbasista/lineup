use axum::{Router, routing::get};

use crate::web::Web;

mod backend;
mod capture;
mod catalog;
mod playlist;

pub(crate) use backend::KodiMusicSelection;

#[path = "../../../src/server/enigma/protocol.rs"]
mod enigma;
#[path = "../../../src/server/kodi/protocol.rs"]
mod kodi;

pub(crate) use kodi::ScopedListener;

pub(crate) fn kodi_routes() -> Router<Web> {
    kodi::routes()
}

pub(crate) fn kodi_ws_routes() -> Router<Web> {
    kodi::ws_routes()
}

pub(crate) async fn serve_kodi_tcp(
    listener: tokio::net::TcpListener,
    web: Web,
    ws_router: Router,
) -> std::io::Result<()> {
    kodi::serve_tcp(listener, web, ws_router).await
}

pub(crate) fn routes() -> Router<Web> {
    kodi::routes()
        .merge(enigma::routes())
        .route("/grab", get(capture::grab))
}

pub(crate) fn allows_native_get(path: &str) -> bool {
    matches!(path, "/jsonrpc" | "/grab")
        || path.starts_with("/image/")
        || enigma::allows_native_get(path)
}

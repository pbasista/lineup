use std::io;

use axum::Router;
use tokio::net::TcpListener;

use super::WebState;

#[path = "kodi/backend.rs"]
pub(super) mod backend;
#[path = "kodi/protocol.rs"]
mod protocol;

pub(super) fn routes() -> Router<WebState> {
    protocol::routes()
}

pub(super) fn ws_routes() -> Router<WebState> {
    protocol::ws_routes()
}

pub(super) async fn serve_tcp(
    listener: TcpListener,
    web: WebState,
    ws_router: Router,
) -> io::Result<()> {
    protocol::serve_tcp(listener, web, ws_router).await
}

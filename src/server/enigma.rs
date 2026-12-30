use axum::Router;

use super::{WebState, kodi::backend};

#[path = "enigma/protocol.rs"]
mod protocol;

pub(super) fn routes() -> Router<WebState> {
    protocol::routes()
}

pub(super) fn allows_native_get(path: &str) -> bool {
    protocol::allows_native_get(path)
}

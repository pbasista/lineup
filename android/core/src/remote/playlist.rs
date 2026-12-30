use serde::Serialize;
use serde_json::{Value, json};

use super::backend::{ApiError, WebState, remote_command};

pub(super) const MAX_KODI_ADD: usize = 8;

pub(super) struct KodiPlaylistEdit {
    pub(super) active: String,
    pub(super) revision: u64,
    pub(super) edit: KodiEdit,
}

pub(super) enum KodiEdit {
    Add {
        urls: Vec<String>,
        position: KodiPosition,
    },
    Swap {
        first: String,
        second: String,
    },
    Open {
        playlist: String,
        key: String,
        restart: bool,
        shuffle: bool,
        repeat: Option<KodiRepeat>,
    },
    Remove {
        key: String,
    },
    Clear,
    Shuffle,
    Repeat {
        mode: Option<KodiRepeat>,
    },
}

pub(super) enum KodiPosition {
    Append,
    Insert { before: Option<String> },
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum KodiRepeat {
    Off,
    One,
    All,
}

pub(super) async fn remote_kodi_playlist(
    web: &WebState,
    request: KodiPlaylistEdit,
) -> Result<Value, ApiError> {
    // Pass revision/key guards to the actor: resolving an index against a new
    // queue here or issuing multiple public commands would race with edits.
    let mut command = match request.edit {
        KodiEdit::Add { urls, position } => {
            let mut add = json!({"action":"add","urls":urls});
            if let KodiPosition::Insert { before: Some(key) } = position {
                add["before"] = Value::String(key);
            }
            add
        }
        KodiEdit::Swap { first, second } => json!({"action":"swap","first":first,"second":second}),
        KodiEdit::Open {
            playlist,
            key,
            restart,
            shuffle,
            repeat,
        } => {
            let mut open = json!({"action":"open","target":playlist,"key":key,"restart":restart,"shuffle":shuffle});
            if let Some(repeat) = repeat {
                open["repeat"] = json!(repeat);
            }
            open
        }
        KodiEdit::Remove { key } => json!({"action":"remove","key":key}),
        KodiEdit::Clear => json!({"action":"clear"}),
        KodiEdit::Shuffle => json!({"action":"shuffle"}),
        KodiEdit::Repeat { mode } => {
            let mut repeat = json!({"action":"repeat"});
            if let Some(mode) = mode {
                repeat["mode"] = json!(mode);
            }
            repeat
        }
    };
    command["op"] = json!("kodi_playlist");
    command["playlist"] = Value::String(request.active);
    command["revision"] = json!(request.revision);
    remote_command(web, "Kodi", command).await
}

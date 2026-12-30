#[path = "../shared/ratings.rs"]
mod client;

use serde_json::Value;

use super::{ApiError, HttpResult, Snapshots, check_key};
use crate::{
    snapshot::Snapshot,
    source::{PublicDns, video_id},
};

fn current_id<'a>(snapshot: &'a Snapshot, key: &str) -> HttpResult<&'a str> {
    check_key(key)?;
    client::current_id(&snapshot["current"], snapshot.queue(), key)
        .map_err(|(status, message)| ApiError::new(status, message))
}

pub(super) async fn lookup(snapshots: &Snapshots, key: &str) -> HttpResult<Value> {
    let snapshot = snapshots.borrow().clone();
    let id = current_id(&snapshot, key)?;
    client::lookup(id)
        .await
        .map_err(|(status, message)| ApiError::new(status, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "kxOuG8jMIgI";
    const OTHER_ID: &str = "dQw4w9WgXcQ";

    #[test]
    fn only_a_current_remote_queue_entry_can_supply_the_outbound_id() {
        let mut snapshot = json!({
            "current": "playing",
            "queue": [{"key":"playing", "id":ID}, {"key":"queued", "id":OTHER_ID}],
            "playlists": [{"items":[{"key":"saved", "id":OTHER_ID}]}]
        });
        let current = Snapshot::from_json(snapshot.clone());
        assert_eq!(current_id(&current, "playing").ok(), Some(ID));
        for key in ["queued", "saved", ID, "invalid/id"] {
            assert!(current_id(&current, key).is_err());
        }
        snapshot["queue"][0]["local"] = json!(true);
        assert!(current_id(&Snapshot::from_json(snapshot.clone()), "playing").is_err());
        snapshot["queue"][0] = json!({"key":"playing", "id":"bad&videoId=other"});
        assert!(current_id(&Snapshot::from_json(snapshot.clone()), "playing").is_err());
        snapshot["current"] = json!("saved");
        assert!(current_id(&Snapshot::from_json(snapshot), "saved").is_err());
    }
}

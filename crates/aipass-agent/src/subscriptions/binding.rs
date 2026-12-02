//! Account-bound continuations use both the route marker and the local login.
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(crate) fn for_account(marker: &str, local: Option<Uuid>) -> String {
    let route = Sha256::digest(marker.as_bytes());
    let account = Sha256::digest(local.as_ref().map_or(&[][..], |id| id.as_bytes()));
    format!("{route:x}:{account:x}")
}

pub(super) fn matches_route(binding: &str, marker: &str) -> bool {
    binding
        .split_once(':')
        .is_some_and(|(route, _)| route == format!("{:x}", Sha256::digest(marker.as_bytes())))
}

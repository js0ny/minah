use std::collections::HashMap;
use std::sync::Mutex;

use crate::contract::InteractionId;
use crate::error::HarnessError;

/// Builds the reply to a pending request and consumes the request only if that succeeds, so the
/// caller can retry a rejected answer. Both happen under one lock: of several concurrent
/// answers, only one gets a reply to send.
pub(crate) fn take_reply<P, R>(
    pending: &Mutex<HashMap<InteractionId, P>>,
    id: &InteractionId,
    build: impl FnOnce(&P) -> Result<R, HarnessError>,
) -> Result<R, HarnessError> {
    let mut map = pending
        .lock()
        .map_err(|_| HarnessError::Protocol("pending interactions mutex poisoned".into()))?;
    let request = map.get(id).ok_or_else(|| {
        HarnessError::InvalidArgument(format!("unknown pending interaction id: {id}"))
    })?;
    let reply = build(request)?;
    map.remove(id);
    Ok(reply)
}

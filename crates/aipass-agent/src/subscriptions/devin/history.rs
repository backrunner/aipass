//! Short-lived continuations scoped to one vault, route credential, session and model.
use super::*;
use aipass_proxy::ResolvedTarget;
use aipass_proxy_conversion::providers::devin::turn::{call_turn, SignedStep, ToolTurn, PREFIX};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Mutex,
    time::Instant,
};
use uuid::Uuid;
#[cfg(test)]
mod tests;

const TTL: Duration = Duration::from_secs(3600);
const CAPACITY: usize = 128;
const EXPIRED: &str = "Devin tool history expired or was revoked; start a new conversation";

#[derive(Clone, Default)]
pub(crate) struct History(Arc<Mutex<HashMap<Uuid, Entry>>>);
struct Entry {
    owner: Uuid,
    binding: String,
    session: String,
    model: String,
    created: Instant,
    turn: Option<ToolTurn>,
}
pub(super) struct Ticket {
    pub id: Uuid,
    history: History,
}
impl Ticket {
    pub fn complete(self, turn: ToolTurn) -> Result<()> {
        let mut entries = self.history.0.lock().map_err(|_| EXPIRED)?;
        let entry = entries
            .get_mut(&self.id)
            .filter(|e| e.created.elapsed() < TTL)
            .ok_or(EXPIRED)?;
        entry.turn = Some(turn);
        Ok(())
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        if let Ok(mut entries) = self.history.0.lock() {
            if entries.get(&self.id).is_some_and(|e| e.turn.is_none()) {
                entries.remove(&self.id);
            }
        }
    }
}
impl History {
    pub(crate) fn retain_targets(&self, ids: &HashSet<Uuid>) {
        if let Ok(mut entries) = self.0.lock() {
            entries.retain(|_, e| ids.contains(&e.owner) && e.created.elapsed() < TTL);
        }
    }
    pub(crate) fn owner(&self, body: &Value, targets: &[ResolvedTarget]) -> Result<Option<Uuid>> {
        let entries = self.0.lock().map_err(|_| EXPIRED)?;
        let mut owner = None;
        for id in aipass_proxy::subscription_history_call_ids(body)
            .into_iter()
            .filter(|id| id.starts_with(PREFIX))
        {
            let entry = call_turn(id)
                .and_then(|id| entries.get(&id))
                .filter(|e| e.created.elapsed() < TTL && e.turn.is_some())
                .ok_or(EXPIRED)?;
            if !targets.is_empty()
                && !targets.iter().any(|t| {
                    t.config.id == entry.owner
                        && crate::subscriptions::binding::matches_route(&entry.binding, &t.api_key)
                })
            {
                return Err(EXPIRED.into());
            }
            if owner
                .replace(entry.owner)
                .is_some_and(|old| old != entry.owner)
            {
                return Err("Devin tool history mixes accounts".into());
            }
        }
        Ok(owner)
    }
    pub(super) fn begin(
        &self,
        owner: Uuid,
        binding: &str,
        session: &str,
        model: &str,
    ) -> Result<Ticket> {
        let mut entries = self.0.lock().map_err(|_| EXPIRED)?;
        entries.retain(|_, e| e.created.elapsed() < TTL);
        if entries.len() >= CAPACITY {
            let oldest = entries
                .iter()
                .filter(|(_, e)| e.turn.is_some())
                .min_by_key(|(_, e)| e.created)
                .map(|(id, _)| *id)
                .ok_or("Devin continuation capacity reached")?;
            entries.remove(&oldest);
        }
        let id = Uuid::new_v4();
        entries.insert(
            id,
            Entry {
                owner,
                binding: binding.into(),
                session: session.into(),
                model: model.into(),
                created: Instant::now(),
                turn: None,
            },
        );
        Ok(Ticket {
            id,
            history: self.clone(),
        })
    }
    pub(super) fn restore(
        &self,
        body: &mut Value,
        owner: Uuid,
        binding: &str,
        session: &str,
        model: &str,
    ) -> Result<BTreeMap<usize, SignedStep>> {
        let entries = self.0.lock().map_err(|_| EXPIRED)?;
        let mut steps = BTreeMap::new();
        let mut native_ids = HashMap::new();
        let mut seen = HashSet::new();
        for (index, message) in body["messages"]
            .as_array_mut()
            .ok_or("Devin messages missing")?
            .iter_mut()
            .enumerate()
        {
            if !native_ids.is_empty() && message["role"] != "tool" {
                return Err("Devin signed tool results are incomplete".into());
            }
            if message["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| {
                    c.pointer("/extra_content/google/thought_signature")
                        .is_some_and(|s| !s.is_null())
                })
            {
                return Err(
                    "Devin signed tool history requires its original AIPass call ID".into(),
                );
            }
            if let Some(id) = message["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["id"].as_str())
                .find(|id| id.starts_with(PREFIX))
            {
                let turn_id = call_turn(id).ok_or(EXPIRED)?;
                if !seen.insert(turn_id) {
                    return Err("Devin signed tool turn appears twice".into());
                }
                let entry = entries.get(&turn_id).ok_or(EXPIRED)?;
                if message["role"] != "assistant"
                    || entry.owner != owner
                    || entry.binding != binding
                    || entry.session != session
                    || entry.model != model
                    || entry.created.elapsed() >= TTL
                {
                    return Err(
                        "Devin tool history belongs to a different account, session or model"
                            .into(),
                    );
                }
                let restored = entry
                    .turn
                    .as_ref()
                    .ok_or(EXPIRED)?
                    .restore(message, &entry.model)?;
                native_ids.extend(restored.ids);
                if let Some(step) = restored.step {
                    steps.insert(index, step);
                }
            }
            if let Some(id) = message["tool_call_id"]
                .as_str()
                .filter(|id| id.starts_with(PREFIX) || !native_ids.is_empty())
            {
                if message["role"] != "tool" {
                    return Err("Devin tool result has the wrong role".into());
                }
                message["tool_call_id"] = json!(native_ids
                    .remove(id)
                    .ok_or("Devin tool result has no matching call")?);
            }
        }
        if !native_ids.is_empty() {
            return Err("Devin signed tool results are incomplete".into());
        }
        Ok(steps)
    }
}

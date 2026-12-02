//! Devin signs an assistant turn after streaming its tool calls. Keep the
//! public IDs stable while the account owner waits for Connect completion.
use super::text;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const PREFIX: &str = "call_aipass_devin_";
const MAX_BYTES: usize = 256 * 1024;

pub fn call_turn(id: &str) -> Option<Uuid> {
    Uuid::parse_str(id.strip_prefix(PREFIX)?.split_once('_')?.0).ok()
}
fn call_id(turn: Uuid, index: usize) -> String {
    format!("{PREFIX}{}_{index}", turn.simple())
}

pub struct SignedStep {
    pub signature: String,
    pub model: String,
}
pub struct RestoredTurn {
    pub step: Option<SignedStep>,
    pub ids: Vec<(String, String)>,
}
struct Call {
    native: String,
    name: String,
    arguments: String,
}
pub struct ToolTurn {
    id: Uuid,
    text: Sha256,
    calls: Vec<Call>,
    signature: String,
    signature_type: String,
    size: usize,
}
impl ToolTurn {
    pub(super) fn new(id: Uuid) -> Self {
        Self {
            id,
            text: Sha256::new(),
            calls: Vec::new(),
            signature: String::new(),
            signature_type: String::new(),
            size: 0,
        }
    }
    fn reserve(&mut self, n: usize) -> Result<(), String> {
        self.size = self.size.saturating_add(n);
        if self.size > MAX_BYTES {
            return Err("Devin tool history exceeds the continuation limit".into());
        }
        Ok(())
    }
    pub(super) fn text(&mut self, text: &str) {
        self.text.update(text.as_bytes());
    }
    pub(super) fn open(&mut self, native: String, name: &str) -> Result<String, String> {
        self.reserve(native.len() + name.len())?;
        if self.calls.iter().any(|c| c.native == native) {
            return Err("duplicate Devin tool ID".into());
        }
        let id = call_id(self.id, self.calls.len());
        self.calls.push(Call {
            native,
            name: name.to_owned(),
            arguments: String::new(),
        });
        Ok(id)
    }
    pub(super) fn arguments(&mut self, args: &str) -> Result<(), String> {
        self.reserve(args.len())?;
        self.calls
            .last_mut()
            .ok_or("missing Devin call")?
            .arguments
            .push_str(args);
        Ok(())
    }
    pub(super) fn signature(&mut self, field: u32, data: &[u8]) -> Result<(), String> {
        self.reserve(data.len())?;
        let fragment = std::str::from_utf8(data).map_err(|_| "invalid Devin signature metadata")?;
        if field == 10 {
            self.signature.push_str(fragment);
        } else {
            self.signature_type = fragment.to_owned();
        }
        Ok(())
    }
    pub(super) fn validate_type(&self) -> Result<(), String> {
        if !self.signature.is_empty()
            && !self.signature_type.is_empty()
            && self.signature_type != "gemini"
        {
            return Err("unexpected signature type on a Devin Gemini turn".into());
        }
        Ok(())
    }
    /// Validate the entire assistant turn before translating its result IDs.
    pub fn restore(&self, message: &mut Value, model: &str) -> Result<RestoredTurn, String> {
        let changed = "Devin signed tool history was modified";
        let seen = text(&message["content"]);
        if Sha256::digest(seen.as_bytes()) != self.text.clone().finalize() {
            return Err(changed.into());
        }
        let calls = message["tool_calls"].as_array_mut().ok_or(changed)?;
        if calls.len() != self.calls.len() {
            return Err(changed.into());
        }
        let mut ids = Vec::with_capacity(calls.len());
        for (i, (call, saved)) in calls.iter_mut().zip(&self.calls).enumerate() {
            let id = call_id(self.id, i);
            let args: Value =
                serde_json::from_str(call["function"]["arguments"].as_str().ok_or(changed)?)
                    .map_err(|_| changed)?;
            let expected: Value = serde_json::from_str(&saved.arguments).map_err(|_| changed)?;
            if call["type"] != "function"
                || call["id"] != id
                || call["function"]["name"] != saved.name
                || args != expected
            {
                return Err(changed.into());
            }
            ids.push((id, saved.native.clone()));
            call["id"] = Value::String(saved.native.clone());
        }
        let step = (!self.signature.is_empty()).then(|| SignedStep {
            signature: self.signature.clone(),
            model: model.to_owned(),
        });
        Ok(RestoredTurn { step, ids })
    }
}

pub(super) struct Capture {
    pub(super) turn: ToolTurn,
    pub(super) save: Box<dyn FnOnce(ToolTurn) -> Result<(), String> + Send>,
}

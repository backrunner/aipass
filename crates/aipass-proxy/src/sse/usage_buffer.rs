//! Streaming SSE usage & completion observation with O(N) incremental scanning
//! and clean draining of single events exceeding 32 MiB.
use super::*;

pub(crate) const USAGE_EVENT_BUFFER_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct SseSignals {
    pub(crate) response_id: Option<String>,
    pub(crate) served_model: Option<String>,
    pub(crate) completed: bool,
    pub(crate) terminal: bool,
    pub(crate) failed: bool,
}

pub(crate) fn extract_served_model(value: &serde_json::Value) -> Option<String> {
    ["/response/model", "/message/model", "/model"]
        .into_iter()
        .find_map(|ptr| value.pointer(ptr).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
}

pub(crate) fn match_model_pricing<'a>(
    catalog: &'a [ModelPricing],
    model: &str,
) -> Option<&'a ModelPricing> {
    catalog
        .iter()
        .filter(|item| item.model == model || model.starts_with(&item.model))
        .max_by_key(|item| item.model.len())
}

pub(crate) fn should_adopt_served_model(request_model: Option<&str>, has_pricing: bool) -> bool {
    request_model.is_none_or(|m| m.trim().is_empty() || m.trim().eq_ignore_ascii_case("auto"))
        || !has_pricing
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DrainState {
    #[default]
    MidLine,
    SawCr,
    LineStart,
    EmptyLineCr,
}

#[derive(Default)]
pub(crate) struct SseUsageBuffer {
    bytes: Vec<u8>,
    scanned: usize,
    line_start: usize,
    pub(crate) oversized_event: bool,
    drain_state: DrainState,
}

pub(crate) trait SseBufferState {
    fn feed<E, L>(&mut self, chunk: &[u8], on_event: E, on_limit: L)
    where
        E: FnMut(&[u8]),
        L: FnMut();
}

impl SseBufferState for SseUsageBuffer {
    fn feed<E, L>(&mut self, chunk: &[u8], mut on_event: E, mut on_limit: L)
    where
        E: FnMut(&[u8]),
        L: FnMut(),
    {
        let mut pos = 0;
        while pos < chunk.len() {
            if self.oversized_event {
                while pos < chunk.len() {
                    let b = chunk[pos];
                    match self.drain_state {
                        DrainState::MidLine => {
                            if b == b'\n' {
                                self.drain_state = DrainState::LineStart;
                                pos += 1;
                            } else if b == b'\r' {
                                self.drain_state = DrainState::SawCr;
                                pos += 1;
                            } else {
                                pos += 1;
                                while pos < chunk.len() && !matches!(chunk[pos], b'\r' | b'\n') {
                                    pos += 1;
                                }
                            }
                        }
                        DrainState::SawCr => {
                            if b == b'\n' {
                                self.drain_state = DrainState::LineStart;
                                pos += 1;
                            } else if b == b'\r' {
                                pos += 1;
                                self.oversized_event = false;
                                self.drain_state = DrainState::MidLine;
                                break;
                            } else {
                                self.drain_state = DrainState::MidLine;
                                pos += 1;
                            }
                        }
                        DrainState::LineStart => {
                            if b == b'\n' {
                                pos += 1;
                                self.oversized_event = false;
                                self.drain_state = DrainState::MidLine;
                                break;
                            } else if b == b'\r' {
                                self.drain_state = DrainState::EmptyLineCr;
                                pos += 1;
                            } else {
                                self.drain_state = DrainState::MidLine;
                                pos += 1;
                            }
                        }
                        DrainState::EmptyLineCr => {
                            if b == b'\n' {
                                pos += 1;
                            }
                            self.oversized_event = false;
                            self.drain_state = DrainState::MidLine;
                            break;
                        }
                    }
                }
                continue;
            }

            let take = (USAGE_EVENT_BUFFER_LIMIT + 2)
                .saturating_sub(self.bytes.len())
                .clamp(1, chunk.len() - pos);
            self.bytes.extend_from_slice(&chunk[pos..pos + take]);
            pos += take;

            let mut idx = self.scanned;
            let mut start = self.line_start;
            let mut consumed = 0usize;
            while idx < self.bytes.len() {
                let b = self.bytes[idx];
                if b == b'\n' {
                    let empty = idx == start;
                    idx += 1;
                    if empty {
                        on_event(&self.bytes[consumed..idx]);
                        consumed = idx;
                    }
                    start = idx;
                } else if b == b'\r' {
                    if idx + 1 >= self.bytes.len() && pos >= chunk.len() {
                        break;
                    }
                    let empty = idx == start;
                    let crlf = self.bytes.get(idx + 1) == Some(&b'\n');
                    idx += if crlf { 2 } else { 1 };
                    if empty {
                        on_event(&self.bytes[consumed..idx]);
                        consumed = idx;
                    }
                    start = idx;
                } else {
                    idx += 1;
                    while idx < self.bytes.len() && !matches!(self.bytes[idx], b'\r' | b'\n') {
                        idx += 1;
                    }
                }
            }
            if consumed > 0 {
                self.bytes.drain(..consumed);
                idx -= consumed;
                start -= consumed;
            }
            self.scanned = idx;
            self.line_start = start;

            if self.bytes.len() > USAGE_EVENT_BUFFER_LIMIT {
                on_limit();
                self.drain_state =
                    if self.scanned < self.bytes.len() && self.bytes[self.scanned] == b'\r' {
                        if self.scanned == self.line_start {
                            DrainState::EmptyLineCr
                        } else {
                            DrainState::SawCr
                        }
                    } else if self.scanned == self.line_start && self.scanned > 0 {
                        DrainState::LineStart
                    } else {
                        DrainState::MidLine
                    };
                self.bytes.clear();
                self.scanned = 0;
                self.line_start = 0;
                self.oversized_event = true;
            }
        }
    }
}

impl SseBufferState for Vec<u8> {
    fn feed<E, L>(&mut self, chunk: &[u8], mut on_event: E, mut on_limit: L)
    where
        E: FnMut(&[u8]),
        L: FnMut(),
    {
        self.extend_from_slice(chunk);
        let mut consumed = 0;
        while let Some(relative_end) = sse_event_boundary_end(&self[consumed..]) {
            let end = consumed + relative_end;
            on_event(&self[consumed..end]);
            consumed = end;
        }
        if consumed > 0 {
            self.drain(..consumed);
        }
        if self.len() > USAGE_EVENT_BUFFER_LIMIT {
            on_limit();
            self.clear();
        }
    }
}

#[cfg(test)]
pub(crate) fn observe_sse_usage<B: SseBufferState>(
    protocol: ProxyProtocol,
    buffer: &mut B,
    chunk: &[u8],
    usage: &mut UsageAccumulator,
) -> SseSignals {
    observe_sse_usage_traced(protocol, buffer, chunk, usage, None)
}

pub(crate) fn observe_sse_usage_traced<B: SseBufferState>(
    protocol: ProxyProtocol,
    buffer: &mut B,
    chunk: &[u8],
    usage: &mut UsageAccumulator,
    mut trace: Option<&mut diagnostics::protocol::ResponseTrace>,
) -> SseSignals {
    let mut signals = SseSignals::default();
    let mut limited = false;
    buffer.feed(
        chunk,
        |event| {
            signals.failed |= sse_event_reports_error(event);
            signals.completed |= sse_event_reports_completion(protocol, event);
            signals.terminal |= sse_event_is_terminal(protocol, event);
            if let Some(data) = sse_event_data(event) {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&data) {
                    if let Some(trace) = trace.as_deref_mut() {
                        trace.observe(&value);
                    }
                    if let Some(model) = extract_served_model(&value) {
                        signals.served_model = Some(model);
                    }
                    if protocol == ProxyProtocol::OpenAiResponses {
                        if let Some(id) = value
                            .pointer("/response/id")
                            .and_then(serde_json::Value::as_str)
                            .and_then(normalize_session_affinity_key)
                        {
                            signals.response_id = Some(id);
                        }
                    }
                    usage.observe(protocol, &value);
                }
            }
        },
        || {
            limited = true;
        },
    );
    if limited {
        if let Some(trace) = trace {
            trace.limited();
        }
    }
    signals
}

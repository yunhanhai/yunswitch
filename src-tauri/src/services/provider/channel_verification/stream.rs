//! Bounded observation of one native Responses stream. Generated text and IDs
//! stay in transient parsing memory and are never included in evidence.
use super::{classify_response, StreamObservation, MAX_BODY};
use crate::proxy::sse::{observed_sse_data, BoundedSseBuffer};
use futures::StreamExt;
use serde_json::Value;
use std::sync::Mutex;
use std::time::Instant;

#[derive(Default)]
struct ResponsesCheck {
    response_id: Option<String>,
    text_item: Option<String>,
    text_index: Option<u64>,
}

impl ResponsesCheck {
    fn event(
        &mut self,
        event: &[u8],
        observation: &Mutex<StreamObservation>,
        elapsed: u64,
    ) -> Option<&'static str> {
        let data = match observed_sse_data(event) {
            Some(data) => data,
            None if event.iter().all(u8::is_ascii_whitespace) || event.starts_with(b":") => {
                return None
            }
            None => return Some("unconfirmed"),
        };
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            return Some("unconfirmed");
        };
        let Some(kind) = value["type"].as_str() else {
            return Some("unconfirmed");
        };
        // An event label that contradicts the JSON cannot establish evidence.
        if std::str::from_utf8(event).ok()?.lines().any(|line| {
            line.strip_prefix("event:")
                .is_some_and(|label| label.trim() != kind)
        }) {
            return Some("unconfirmed");
        }
        if value
            .get("response_id")
            .is_some_and(|id| id.as_str() != self.response_id.as_deref())
        {
            return Some("unconfirmed");
        }
        match kind {
            "response.created" => {
                let response = &value["response"];
                let id = response["id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 256);
                if self.response_id.is_some()
                    || response["object"] != "response"
                    || id.is_none()
                    || !matches!(response["status"].as_str(), Some("in_progress" | "queued"))
                {
                    return Some("unconfirmed");
                }
                self.response_id = id.map(str::to_owned);
            }
            "response.output_text.delta" => {
                let Some(item) = value["item_id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 256)
                else {
                    return Some("unconfirmed");
                };
                if self.response_id.is_none()
                    || self.text_item.as_deref() != Some(item)
                    || value["output_index"].as_u64() != self.text_index
                    || value["content_index"] != 0
                {
                    return Some("unconfirmed");
                }
                let Some(text) = value["delta"].as_str() else {
                    return Some("unconfirmed");
                };
                if !text.trim().is_empty() {
                    if let Ok(mut progress) = observation.lock() {
                        progress.first_text_ms.get_or_insert(elapsed);
                    }
                }
            }
            "response.completed" | "response.failed" | "response.incomplete" => {
                let response = &value["response"];
                let matches_id = self
                    .response_id
                    .as_deref()
                    .is_some_and(|id| response["id"].as_str() == Some(id));
                if !matches_id {
                    return Some("unconfirmed");
                }
                let terminal = match kind {
                    "response.completed" if response["status"] == "completed" => "completed",
                    "response.failed" if response["status"] == "failed" => "failed",
                    "response.incomplete" if response["status"] == "incomplete" => "incomplete",
                    _ => return Some("unconfirmed"),
                };
                let text_seen = if let Ok(mut progress) = observation.lock() {
                    progress.terminal = Some(terminal);
                    progress.first_text_ms.is_some()
                } else {
                    false
                };
                if terminal == "failed" {
                    return Some("upstreamError");
                }
                let matches_item = self.text_item.as_deref().is_some_and(|id| {
                    self.text_index
                        .and_then(|index| {
                            response["output"]
                                .as_array()?
                                .get(usize::try_from(index).ok()?)
                        })
                        .is_some_and(|item| {
                            item["id"].as_str() == Some(id)
                                && item["type"] == "message"
                                && item["role"] == "assistant"
                                && (item.get("status").is_none() || item["status"] == "completed")
                                && item["content"].as_array().is_some_and(|parts| {
                                    !parts.is_empty()
                                        && parts.iter().all(|part| {
                                            part["type"] == "output_text"
                                                && part["text"]
                                                    .as_str()
                                                    .is_some_and(|text| !text.trim().is_empty())
                                        })
                                })
                        })
                });
                return Some(
                    if terminal == "completed"
                        && text_seen
                        && matches_item
                        && classify_response("codex", response) == "succeeded"
                    {
                        "succeeded"
                    } else {
                        "unconfirmed"
                    },
                );
            }
            "error" => {
                if let Ok(mut progress) = observation.lock() {
                    progress.terminal = Some("error");
                }
                return Some("upstreamError");
            }
            "response.output_item.added" | "response.output_item.done" => {
                if !matches!(
                    value["item"]["type"].as_str(),
                    Some("message" | "reasoning")
                ) {
                    return Some("unconfirmed");
                }
                if self.response_id.is_none()
                    || (kind == "response.output_item.done"
                        && value["item"]
                            .get("status")
                            .is_some_and(|status| status != "completed"))
                {
                    return Some("unconfirmed");
                }
                if value["item"]["type"] == "message" {
                    let item = value["item"]["id"]
                        .as_str()
                        .filter(|id| !id.is_empty() && id.len() <= 256);
                    if self.response_id.is_none()
                        || value["item"]["role"] != "assistant"
                        || item.is_none()
                        || value["output_index"].as_u64().is_none()
                        || self.text_item.as_deref().is_some_and(|id| Some(id) != item)
                        || self
                            .text_index
                            .is_some_and(|index| Some(index) != value["output_index"].as_u64())
                    {
                        return Some("unconfirmed");
                    }
                    self.text_item = item.map(str::to_owned);
                    self.text_index = value["output_index"].as_u64();
                }
            }
            "response.in_progress" | "response.queued" => {
                if self
                    .response_id
                    .as_deref()
                    .is_none_or(|id| value["response"]["id"].as_str() != Some(id))
                    || value["response"]["object"] != "response"
                    || value["response"]["status"].as_str() != kind.strip_prefix("response.")
                {
                    return Some("unconfirmed");
                }
            }
            "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done" => {}
            _ => return Some("unconfirmed"),
        }
        None
    }
}

pub(super) async fn read_stream(
    response: reqwest::Response,
    observation: &Mutex<StreamObservation>,
    started: Instant,
) -> &'static str {
    let mut bytes = response.bytes_stream();
    let mut received = 0usize;
    let mut buffer = BoundedSseBuffer::default();
    let mut check = ResponsesCheck::default();
    while let Some(chunk) = bytes.next().await {
        let Ok(chunk) = chunk else {
            return "transport";
        };
        received = received.saturating_add(chunk.len());
        if received > MAX_BODY {
            return "tooLarge";
        }
        let mut remaining = chunk.as_ref();
        while let Some(event) = buffer.next_event(&mut remaining) {
            if let Some(outcome) =
                check.event(event, observation, started.elapsed().as_millis() as u64)
            {
                return outcome;
            }
        }
    }
    // Neither EOF, [DONE], nor a text delta proves protocol completion.
    "unconfirmed"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(value: Value) -> Vec<u8> {
        format!(
            "event: {}\r\ndata: {value}\r\n",
            value["type"].as_str().unwrap()
        )
        .into_bytes()
    }
    fn start(check: &mut ResponsesCheck, progress: &Mutex<StreamObservation>) {
        assert!(check.event(&event(json!({"type":"response.created","response":{"id":"synthetic-response","object":"response","status":"in_progress"}})), progress, 1).is_none());
        assert!(check.event(&event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","id":"synthetic-item"}})), progress, 2).is_none());
    }
    fn delta() -> Value {
        json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"synthetic-item","delta":"private-合成-output"})
    }
    fn terminal() -> Value {
        json!({"type":"response.completed","response":{"object":"response","id":"synthetic-response","status":"completed","output":[{"id":"synthetic-item","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"private-合成-output"}]}]}})
    }

    #[test]
    fn stream_requires_correlated_text_and_complete_terminal_without_retaining_content() {
        let mut check = ResponsesCheck::default();
        let progress = Mutex::new(StreamObservation::default());
        start(&mut check, &progress);
        assert!(check.event(&event(delta()), &progress, 12).is_none());
        assert_eq!(
            check.event(&event(terminal()), &progress, 20),
            Some("succeeded")
        );
        let progress = progress.lock().unwrap();
        assert_eq!(progress.first_text_ms, Some(12));
        assert_eq!(progress.terminal, Some("completed"));
        let safe = serde_json::to_string(&*progress).unwrap();
        assert!(!safe.contains("private"));
        assert!(!safe.contains("synthetic-item"));
    }
    #[test]
    fn stream_does_not_infer_success_from_done_missing_text_mismatched_or_incomplete_terminal() {
        for scenario in [
            "done",
            "noText",
            "wrongResponse",
            "wrongItem",
            "incomplete",
            "failed",
            "mixedIncomplete",
            "tool",
            "label",
        ] {
            let mut check = ResponsesCheck::default();
            let progress = Mutex::new(StreamObservation::default());
            start(&mut check, &progress);
            if scenario != "noText" {
                check.event(&event(delta()), &progress, 7);
            }
            let mut terminal = terminal();
            match scenario {
                "done" => {
                    assert_eq!(
                        check.event(b"data: [DONE]\n", &progress, 9),
                        Some("unconfirmed")
                    );
                    continue;
                }
                "wrongResponse" => terminal["response"]["id"] = "other".into(),
                "wrongItem" => terminal["response"]["output"][0]["id"] = "other".into(),
                "incomplete" => {
                    terminal["type"] = "response.incomplete".into();
                    terminal["response"]["status"] = "incomplete".into();
                }
                "failed" => {
                    terminal["type"] = "response.failed".into();
                    terminal["response"]["status"] = "failed".into();
                }
                "mixedIncomplete" => terminal["response"]["output"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"type":"reasoning","status":"incomplete"})),
                "tool" => {
                    assert_eq!(check.event(&event(json!({"type":"response.output_item.added","item":{"type":"function_call","arguments":"private"}})),&progress,8),Some("unconfirmed"));
                    continue;
                }
                "label" => {
                    let bytes = format!("event: response.failed\ndata: {terminal}\n");
                    assert_eq!(
                        check.event(bytes.as_bytes(), &progress, 9),
                        Some("unconfirmed")
                    );
                    continue;
                }
                _ => {}
            }
            assert_ne!(
                check.event(&event(terminal), &progress, 9),
                Some("succeeded"),
                "{scenario}"
            );
        }
    }
    #[test]
    fn stream_byte_fragments_multiline_crlf_heartbeats_and_eof_keep_truthful_progress() {
        let progress = Mutex::new(StreamObservation::default());
        let mut check = ResponsesCheck::default();
        let mut buffer = BoundedSseBuffer::default();
        let data = [
            json!({"type":"response.created","response":{"id":"synthetic-response","object":"response","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","role":"assistant","id":"synthetic-item"}}),
            delta(),
            terminal(),
        ];
        let mut bytes = b": heartbeat\r\n\r\n".to_vec();
        for value in data {
            bytes.extend(event(value));
            bytes.extend(b"\r\n");
        }
        let mut outcome = None;
        for byte in bytes.chunks(1) {
            let mut input = byte;
            while let Some(event) = buffer.next_event(&mut input) {
                if let Some(result) = check.event(event, &progress, 15) {
                    outcome = Some(result);
                }
            }
        }
        assert_eq!(outcome, Some("succeeded"));
        assert_eq!(progress.lock().unwrap().first_text_ms, Some(15));
    }

    #[test]
    fn stream_explicit_conflicts_cannot_be_overridden_by_a_later_snapshot() {
        for value in [
            json!({"type":"response.in_progress","response":{"id":"other","object":"response","status":"in_progress"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"synthetic-item","type":"message","role":"assistant","status":"incomplete"}}),
            json!({"type":"response.output_text.delta","response_id":"other","item_id":"synthetic-item","output_index":0,"content_index":0,"delta":"private"}),
        ] {
            let mut check = ResponsesCheck::default();
            let progress = Mutex::new(StreamObservation::default());
            start(&mut check, &progress);
            assert_eq!(
                check.event(&event(value), &progress, 3),
                Some("unconfirmed")
            );
        }
    }

    #[test]
    fn stream_other_text_cannot_complete_an_empty_correlated_item() {
        let mut check = ResponsesCheck::default();
        let progress = Mutex::new(StreamObservation::default());
        start(&mut check, &progress);
        assert!(check.event(&event(delta()), &progress, 3).is_none());
        let mut end = terminal();
        let mut other = end["response"]["output"][0].clone();
        other["id"] = "another-complete-item".into();
        end["response"]["output"][0]["content"] = serde_json::json!([]);
        end["response"]["output"]
            .as_array_mut()
            .unwrap()
            .push(other);
        assert_eq!(check.event(&event(end), &progress, 4), Some("unconfirmed"));
        assert_eq!(progress.lock().unwrap().terminal, Some("completed"));
    }
}

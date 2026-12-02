use super::{GeminiAdapter, GeminiChatResponse};
use crate::adapter::adapters::support::{StreamerCapturedData, StreamerOptions, new_frame_tap};
use crate::adapter::inter_stream::{InterStreamEnd, InterStreamEvent, InterStreamThoughtBlock};
use crate::chat::{ChatOptionsSet, CustomPart, StopReason, ToolCall};
use crate::webc::{Event, EventSourceStream};
use crate::{Error, ModelIden, Result};
use serde_json::Value;
use std::pin::Pin;
use std::task::{Context, Poll};
use value_ext::JsonValueExt as _;

use super::{GeminiPart, GeminiPartData};

use std::collections::VecDeque;

pub struct GeminiStreamer {
	inner: EventSourceStream,
	options: StreamerOptions,

	// -- Set by the poll_next
	/// Once set, the next call to `poll_next` returns `Poll::Ready(None)` and stops polling
	/// the underlying SSE stream. Set right after the synthesized `InterStreamEvent::End` is yielded.
	done: bool,
	captured_data: StreamerCapturedData,
	captured_server_tool_parts: Vec<InterStreamThoughtBlock>,
	pending_events: VecDeque<InterStreamEvent>,
	tool_call_counter: usize,
}

impl GeminiStreamer {
	pub fn new(inner: EventSourceStream, model_iden: ModelIden, options_set: ChatOptionsSet<'_, '_>) -> Self {
		let frame_tap = new_frame_tap(&model_iden, &options_set);

		Self {
			inner: inner.with_frame_tap(frame_tap),
			done: false,
			options: StreamerOptions::new(model_iden, options_set),
			captured_data: Default::default(),
			captured_server_tool_parts: Vec::new(),
			pending_events: VecDeque::new(),
			tool_call_counter: 0,
		}
	}

	/// Clones the frame tap (if any), so `ChatStream` can fire the terminal sink hooks.
	pub fn frame_tap(&self) -> Option<crate::webc::FrameTap> {
		self.inner.frame_tap()
	}

	/// Build the terminal `InterStreamEvent::End` from captured state and queue it.
	/// Drains all `captured_data` fields so subsequent calls return defaults.
	fn queue_end_event(&mut self) {
		let inter_stream_end = InterStreamEnd {
			captured_usage: self.captured_data.usage.take(),
			captured_stop_reason: self.captured_data.stop_reason.take().map(StopReason::from),
			captured_text_content: self.captured_data.content.take(),
			captured_reasoning_content: self.captured_data.reasoning_content.take(),
			captured_reasoning_items: None,
			captured_tool_calls: self.captured_data.tool_calls.take(),
			captured_thought_signatures: self.captured_data.thought_signatures.take(),
			captured_thought_blocks: (!self.captured_server_tool_parts.is_empty())
				.then(|| std::mem::take(&mut self.captured_server_tool_parts)),
			captured_response_id: None,
		};
		self.pending_events.push_back(InterStreamEvent::End(inter_stream_end));
	}

	/// Pop the next pending event. If it is `End`, also flip `self.done` so we stop
	/// polling the upstream SSE on the next call.
	fn pop_pending(&mut self) -> Option<InterStreamEvent> {
		let event = self.pending_events.pop_front()?;
		if matches!(event, InterStreamEvent::End(_)) {
			self.done = true;
		}
		Some(event)
	}
}

impl futures::Stream for GeminiStreamer {
	type Item = Result<InterStreamEvent>;

	fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
		if self.done {
			return Poll::Ready(None);
		}

		// 1. Drain queued events first (content from prior chunk, or terminal End)
		if let Some(event) = self.pop_pending() {
			return Poll::Ready(Some(Ok(event)));
		}

		while let Poll::Ready(item) = Pin::new(&mut self.inner).poll_next(cx) {
			match item {
				Some(Ok(Event::Open)) => return Poll::Ready(Some(Ok(InterStreamEvent::Start))),
				Some(Ok(Event::Message(message))) => {
					// -- Parse the data payload as JSON (one Gemini chunk per SSE frame)
					let json_block = match serde_json::from_str::<Value>(&message.data) {
						Ok(v) => v,
						Err(serde_error) => {
							let err = Error::StreamParse {
								model_iden: self.options.model_iden.clone(),
								serde_error,
							};
							tracing::error!("Gemini Adapter Stream Error: {}", err);
							return Poll::Ready(Some(Err(err)));
						}
					};

					// -- Decode the chunk into the shared GeminiChatResponse shape
					let model_iden = self.options.model_iden.clone();
					let gemini_response = match GeminiAdapter::body_to_gemini_chat_response_with_counter(
						&model_iden,
						json_block,
						&mut self.tool_call_counter,
					) {
						Ok(r) => r,
						Err(err) => {
							tracing::error!("Gemini Adapter Stream Error: {}", err);
							return Poll::Ready(Some(Err(err)));
						}
					};

					let GeminiChatResponse {
						content,
						usage,
						stop_reason,
					} = gemini_response;

					// -- Capture stop_reason if present (typically in the last chunk)
					let is_final_chunk = stop_reason.is_some();
					if stop_reason.is_some() {
						self.captured_data.stop_reason = stop_reason;
					}

					// -- Extract text, reasoning, and tool calls from content parts.
					// Gemini can return multiple functionCall parts in a single
					// streaming chunk (parallel tool calls), so we collect all of them.
					let mut stream_text_content: String = String::new();
					let mut stream_reasoning_content: Option<String> = None;
					let mut stream_tool_calls: Vec<ToolCall> = Vec::new();
					let mut stream_thoughts: Vec<String> = Vec::new();

					for GeminiPart {
						data,
						thought_signature,
					} in content
					{
						stream_thoughts.extend(thought_signature);
						match data {
							GeminiPartData::Reasoning(reasoning) => {
								stream_reasoning_content.get_or_insert_default().push_str(&reasoning);
							}
							GeminiPartData::Text(text) => stream_text_content.push_str(&text),
							GeminiPartData::Binary(_) => {
								// For now, we do not stream binary content.
							}
							// Carries its own signature in `thought_signatures`.
							GeminiPartData::ToolCall(tool_call) => stream_tool_calls.push(tool_call),
							GeminiPartData::ServerTool(mut raw) => {
								let earlier = self.captured_data.tool_calls.as_ref().map_or(0, Vec::len)
									+ stream_tool_calls.len();
								let _ = raw.x_insert(super::adapter_impl::GENAI_CALLS_BEFORE_KEY, earlier);
								let model_iden = Some(self.options.model_iden.clone());
								self.captured_server_tool_parts
									.push(InterStreamThoughtBlock::Custom(CustomPart { model_iden, data: raw }));
							}
						}
					}

					// -- Always capture usage from the chunk if requested. Gemini sends usage on
					// every chunk; the last value (usually on the finishReason chunk) wins.
					if self.options.capture_usage {
						self.captured_data.usage = Some(usage);
					}

					// -- Queue Events. Priority: Thought -> Reasoning -> Text -> ToolCall

					for thought in stream_thoughts {
						self.captured_data
							.thought_signatures
							.get_or_insert_with(Vec::new)
							.push(thought.clone());
						self.pending_events.push_back(InterStreamEvent::ThoughtSignatureChunk(thought));
					}

					if let Some(reasoning_content) = stream_reasoning_content {
						if self.options.capture_reasoning_content {
							match self.captured_data.reasoning_content {
								Some(ref mut rc) => rc.push_str(&reasoning_content),
								None => self.captured_data.reasoning_content = Some(reasoning_content.clone()),
							}
						}
						self.pending_events
							.push_back(InterStreamEvent::ReasoningChunk(reasoning_content));
					}

					if !stream_text_content.is_empty() {
						if self.options.capture_content {
							match self.captured_data.content {
								Some(ref mut c) => c.push_str(&stream_text_content),
								None => self.captured_data.content = Some(stream_text_content.clone()),
							}
						}
						self.pending_events.push_back(InterStreamEvent::Chunk(stream_text_content));
					}

					for mut tool_call in stream_tool_calls {
						if self.options.capture_tool_calls {
							let calls = self.captured_data.tool_calls.get_or_insert_with(Vec::new);
							if let Some(existing) = calls.iter_mut().find(|call| call.call_id == tool_call.call_id) {
								// An argument snapshot need not repeat continuation metadata.
								if tool_call.thought_signatures.is_none() {
									tool_call.thought_signatures = existing.thought_signatures.clone();
								}
								*existing = tool_call.clone();
							} else {
								calls.push(tool_call.clone());
							}
						}
						self.pending_events.push_back(InterStreamEvent::ToolCallChunk(tool_call));
					}

					// -- If this chunk carried a finishReason, queue the terminal End right after
					// the chunk's own events. Gemini SSE has no separate [DONE] sentinel, so the
					// finishReason marks end-of-stream.
					if is_final_chunk {
						self.queue_end_event();
					}

					if let Some(event) = self.pop_pending() {
						return Poll::Ready(Some(Ok(event)));
					}
				}
				Some(Err(err)) => {
					tracing::error!("Gemini Adapter Stream Error: {}", err);
					return Poll::Ready(Some(Err(Error::WebStream {
						model_iden: self.options.model_iden.clone(),
						cause: err.to_string(),
						error: err,
					})));
				}
				None => {
					// Defensive fallback: stream closed without a finishReason chunk. Still
					// emit a terminal End so downstream consumers can finalize.
					self.queue_end_event();
					if let Some(event) = self.pop_pending() {
						return Poll::Ready(Some(Ok(event)));
					}
					return Poll::Ready(None);
				}
			}
		}
		Poll::Pending
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::adapter::AdapterKind;
	use crate::chat::ChatOptions;
	use crate::webc::StreamRequest;
	use futures::StreamExt;
	use serde_json::json;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	async fn stream_calls(provider_ids: bool, partial_update: bool) -> (Vec<ToolCall>, Vec<ToolCall>) {
		let mut body = String::new();
		for index in 0..37 {
			let mut call = json!({"name":"lookup_person", "args":{"person":index}});
			if provider_ids {
				call["id"] = json!(format!("provider:{index}"));
			}
			body.push_str(&format!(
				"data: {}\n\n",
				json!({"candidates":[{"content":{"parts":[{"functionCall":call,"thoughtSignature":"signature"}]}}]})
			));
		}
		if partial_update {
			body.push_str(&format!("data: {}\n\n", json!({"candidates":[{"content":{"parts":[{"functionCall":{"id":"provider:0","name":"lookup_person","args":{"person":0,"complete":true}}}]}}]})));
		}
		body.push_str("data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n");
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server = tokio::spawn(async move {
			let (mut socket, _) = listener.accept().await.unwrap();
			let mut request = vec![0; 4096];
			socket.read(&mut request).await.unwrap();
			socket
				.write_all(
					format!(
						"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
						body.len(),
						body
					)
					.as_bytes(),
				)
				.await
				.unwrap();
		});
		let options = ChatOptions::default().with_capture_tool_calls(true);
		let mut stream = GeminiStreamer::new(
			EventSourceStream::new(StreamRequest::new(
				reqwest::Client::new().get(format!("http://{addr}/")),
				None,
				None,
			)),
			ModelIden::new(AdapterKind::Gemini, "gemini-test"),
			ChatOptionsSet::default().with_chat_options(Some(&options)),
		);
		let mut chunks = Vec::new();
		let mut captured = Vec::new();
		while let Some(event) = stream.next().await {
			match event.unwrap() {
				InterStreamEvent::ToolCallChunk(call) => chunks.push(call),
				InterStreamEvent::End(end) => captured = end.captured_tool_calls.unwrap(),
				_ => {}
			}
		}
		server.await.unwrap();
		(chunks, captured)
	}

	#[tokio::test]
	async fn gemini_missing_ids_remain_distinct_across_stream_frames() {
		let (chunks, captured) = stream_calls(false, false).await;
		assert_eq!(chunks.len(), 37);
		assert_eq!(captured.len(), 37);
		for (index, (chunk, call)) in chunks.iter().zip(&captured).enumerate() {
			assert_eq!(call.call_id, format!("call#lookup_person#{index}"));
			assert_eq!(chunk.call_id, call.call_id);
			assert_eq!(call.fn_arguments["person"], index);
		}
	}

	#[tokio::test]
	async fn gemini_provider_ids_and_updated_call_keep_one_captured_entry() {
		let (chunks, captured) = stream_calls(true, true).await;
		assert_eq!(chunks.len(), 38);
		assert_eq!(captured.len(), 37);
		for (index, call) in captured.iter().enumerate() {
			assert_eq!(call.call_id, format!("provider:{index}"));
		}
		assert_eq!(chunks[0].call_id, chunks[37].call_id);
		assert_eq!(captured[0].thought_signatures, Some(vec!["signature".to_string()]));
		assert_eq!(chunks[37].thought_signatures, captured[0].thought_signatures);
		assert_eq!(captured[0].fn_arguments, json!({"person":0,"complete":true}));
	}
}

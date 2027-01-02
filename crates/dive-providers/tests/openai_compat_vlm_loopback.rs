use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dive_core::config::{RealtimeProviderConfig, VadMode};
use dive_core::secret::SecretString;
use dive_providers::openai_compat::OpenAiCompatVlmProvider;
use dive_providers::realtime::{
    ExtraImage, FunctionCallOutput, NextRequestOptions, RealtimeEvent, RealtimeModality,
    RealtimeProvider, RealtimeSender, RealtimeSessionConfig, TokenUsage, ToolDefinition,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const FAKE_API_KEY: &str = "sk-fake-loopback-key";

struct CapturedRequest {
    head: String,
    body: String,
}

fn sse_body(chunks: &[Value]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(chunk).expect("serialize chunk"));
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn parallel_tools_sse() -> String {
    sse_body(&[
        json!({"choices":[{"delta":{"reasoning_content":"hidden reasoning"}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"desktop_","arguments":"{\"x\":"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_2","function":{"name":"desktop_click","arguments":"{\"y\":2}"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"click","arguments":"1}"}}]}}]}),
    ])
}

fn text_sse(parts: &[&str]) -> String {
    let mut chunks: Vec<Value> = parts
        .iter()
        .map(|part| json!({"choices":[{"delta":{"content":part}}]}))
        .collect();
    chunks.push(json!({
        "choices": [],
        "usage": {
            "prompt_tokens": 11,
            "completion_tokens": 7,
            "total_tokens": 18,
            "prompt_tokens_details": {"cached_tokens": 3}
        }
    }));
    sse_body(&chunks)
}

async fn write_sse_response(stream: &mut TcpStream, body: &str) {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.flush().await;
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_request(stream: &mut TcpStream) -> Option<CapturedRequest> {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 4096];
    loop {
        let read = stream.read(&mut temp).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&temp[..read]);
        let Some(header_end) = find_header_end(&buffer) else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let content_length = head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if key.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            let read = stream.read(&mut temp).await.ok()?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&temp[..read]);
        }
        let body_end = (body_start + content_length).min(buffer.len());
        let body = String::from_utf8_lossy(&buffer[body_start..body_end]).to_string();
        return Some(CapturedRequest { head, body });
    }
}

async fn spawn_mock_server() -> (u16, mpsc::Receiver<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let port = listener.local_addr().expect("local addr").port();
    let (request_tx, request_rx) = mpsc::channel::<CapturedRequest>(16);
    let counter = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        let parallel_sse = parallel_tools_sse();
        let hello_sse = text_sse(&["你", "好"]);
        let recovery_sse = text_sse(&["恢", "复"]);
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let request_tx = request_tx.clone();
            let parallel_sse = parallel_sse.clone();
            let hello_sse = hello_sse.clone();
            let recovery_sse = recovery_sse.clone();
            tokio::spawn(async move {
                if let Some(request) = read_request(&mut stream).await {
                    let _ = request_tx.send(request).await;
                }
                match index {
                    0 => write_sse_response(&mut stream, &parallel_sse).await,
                    1 => write_sse_response(&mut stream, &hello_sse).await,
                    2 => {
                        let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream
                            .write_all(
                                b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
                            )
                            .await;
                        let _ = stream.flush().await;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                    _ => write_sse_response(&mut stream, &recovery_sse).await,
                }
            });
        }
    });
    (port, request_rx)
}

async fn next_event(events: &mut dive_providers::RealtimeEventStream) -> RealtimeEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("timed out waiting for provider event")
        .expect("provider event stream ended")
}

async fn next_request(requests: &mut mpsc::Receiver<CapturedRequest>) -> CapturedRequest {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("timed out waiting for HTTP request")
        .expect("request channel closed")
}

fn header_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.eq_ignore_ascii_case(name) {
            Some(value.trim().to_owned())
        } else {
            None
        }
    })
}

async fn no_request_within(requests: &mut mpsc::Receiver<CapturedRequest>, ms: u64) {
    assert!(
        tokio::time::timeout(Duration::from_millis(ms), requests.recv())
            .await
            .is_err(),
        "unexpected HTTP request"
    );
}

async fn collect_until_response_done(
    events: &mut dive_providers::RealtimeEventStream,
) -> (
    Vec<String>,
    Vec<dive_providers::FunctionCallRequest>,
    String,
    String,
    Option<TokenUsage>,
) {
    let mut deltas = Vec::new();
    let mut calls = Vec::new();
    let mut done_text = String::new();
    loop {
        match next_event(events).await {
            RealtimeEvent::TextDelta { delta, .. } => deltas.push(delta),
            RealtimeEvent::TextDone { text, .. } => done_text = text,
            RealtimeEvent::FunctionCallDone(call) => calls.push(call),
            RealtimeEvent::ResponseDone {
                response_id, usage, ..
            } => {
                return (
                    deltas,
                    calls,
                    done_text,
                    response_id.unwrap_or_default(),
                    usage,
                );
            }
            RealtimeEvent::Unknown { event_type, raw } => {
                panic!("unexpected event {event_type}: {raw}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}

fn provider_for(port: u16) -> OpenAiCompatVlmProvider {
    OpenAiCompatVlmProvider::new(
        "dashscope_vlm".to_owned(),
        RealtimeProviderConfig {
            kind: "openai_compat_vlm".to_owned(),
            workspace_id: None,
            api_key: SecretString::new(FAKE_API_KEY),
            endpoint: format!("http://127.0.0.1:{port}/compatible-mode/v1"),
            model: "deepseek-v4.1-flash-test".to_owned(),
            vad_mode: None,
            voice: None,
            thinking: Some("disabled".to_owned()),
            session_header: Some("x-opencode-session".to_owned()),
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_compat_vlm_parallel_tools_cancel_and_recovery() {
    let (port, mut requests) = spawn_mock_server().await;
    let wire_events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let wire_capture = Arc::clone(&wire_events);
    let provider = provider_for(port).with_wire_sink(Arc::new(move |direction, value| {
        if let Ok(mut guard) = wire_capture.lock() {
            guard.push((direction.to_owned(), value.clone()));
        }
    }));
    let session = RealtimeSessionConfig {
        modalities: vec![RealtimeModality::Text],
        instructions: Some("You are a test desktop assistant.".to_owned()),
        voice: None,
        input_audio_format: None,
        vad_mode: VadMode::SemanticVad,
        tools: vec![ToolDefinition {
            name: "desktop_click".to_owned(),
            description: "click a point".to_owned(),
            parameters: json!({"type": "object", "properties": {"x": {"type": "number"}}}),
        }],
    };
    let connection = provider.connect(session).await.expect("connect");
    let (sender, mut events): (RealtimeSender, _) = connection.split();

    sender
        .send_image_jpeg(vec![0xFF, 0xD8, 0xFF, 0xD9])
        .await
        .expect("send image");
    sender
        .send_text("请点击测试按钮", true)
        .await
        .expect("send text");

    let request1 = next_request(&mut requests).await;
    let lower_head = request1.head.to_ascii_lowercase();
    assert!(request1
        .head
        .starts_with("POST /compatible-mode/v1/chat/completions HTTP/1.1"));
    assert!(lower_head.contains(&format!("authorization: bearer {}", FAKE_API_KEY)));
    let session1 = header_value(&request1.head, "x-opencode-session")
        .expect("session header present on first request");
    assert!(!session1.is_empty());
    assert!(session1.starts_with("sess-"));
    let body1: Value = serde_json::from_str(&request1.body).expect("request body json");
    assert_eq!(body1["model"], "deepseek-v4.1-flash-test");
    assert_eq!(body1["stream"], true);
    assert_eq!(body1["stream_options"]["include_usage"], true);
    assert_eq!(body1["thinking"]["type"], "disabled");
    assert_eq!(body1["messages"][0]["role"], "system");
    assert_eq!(body1["tools"][0]["function"]["name"], "desktop_click");
    assert!(body1.to_string().contains("data:image/jpeg;base64,"));

    let (deltas, calls, done_text, response_id, usage1) =
        collect_until_response_done(&mut events).await;
    assert!(usage1.is_none());
    assert!(done_text.is_empty());
    assert!(deltas.is_empty());
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].call_id, "call_1");
    assert_eq!(calls[0].name, "desktop_click");
    assert_eq!(calls[0].arguments_json, "{\"x\":1}");
    assert_eq!(calls[1].call_id, "call_2");
    assert_eq!(calls[1].name, "desktop_click");
    assert_eq!(calls[1].arguments_json, "{\"y\":2}");
    assert_eq!(response_id, "resp_1");
    no_request_within(&mut requests, 150).await;

    sender
        .send_function_call_output(
            FunctionCallOutput {
                call_id: "call_1".to_owned(),
                output: "{\"ok\":true}".to_owned(),
            },
            true,
        )
        .await
        .expect("send tool 1");
    no_request_within(&mut requests, 150).await;

    sender
        .send_function_call_output(
            FunctionCallOutput {
                call_id: "call_2".to_owned(),
                output: "{\"ok\":true}".to_owned(),
            },
            true,
        )
        .await
        .expect("send tool 2");
    let request2 = next_request(&mut requests).await;
    let session2 = header_value(&request2.head, "x-opencode-session")
        .expect("session header present on second request");
    assert_eq!(
        session2, session1,
        "session header must stay stable within one connection"
    );
    let body2: Value = serde_json::from_str(&request2.body).expect("request2 json");
    let messages2 = body2["messages"].as_array().expect("messages array");
    let tool_messages: Vec<&Value> = messages2
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(tool_messages.len(), 2);
    let tool_ids: Vec<&str> = tool_messages
        .iter()
        .filter_map(|message| message["tool_call_id"].as_str())
        .collect();
    assert!(tool_ids.contains(&"call_1"));
    assert!(tool_ids.contains(&"call_2"));
    assert!(messages2.iter().any(|message| {
        message["role"] == "assistant"
            && message["tool_calls"]
                .as_array()
                .is_some_and(|calls| calls.len() == 2)
    }));

    let (deltas2, calls2, done_text2, response_id2, usage2) =
        collect_until_response_done(&mut events).await;
    assert_eq!(deltas2, vec!["你".to_owned(), "好".to_owned()]);
    assert_eq!(done_text2, "你好");
    assert!(calls2.is_empty());
    assert_eq!(response_id2, "resp_2");
    let usage2 = usage2.expect("usage parsed from tail chunk");
    assert_eq!(usage2.prompt_tokens, Some(11));
    assert_eq!(usage2.completion_tokens, Some(7));
    assert_eq!(usage2.total_tokens, Some(18));
    assert_eq!(usage2.cached_tokens, Some(3));
    {
        let wire_entries = wire_events.lock().expect("wire events lock");
        assert!(!wire_entries.is_empty());
        let has_request = wire_entries.iter().any(|(direction, value)| {
            direction == "request"
                && value["stream_options"]["include_usage"] == true
                && !value.to_string().contains("data:image")
        });
        assert!(
            has_request,
            "wire trace must include sanitized request metadata"
        );
        for (_, value) in wire_entries.iter() {
            let text = value.to_string();
            assert!(!text.contains(FAKE_API_KEY));
            assert!(!text.contains("data:image/jpeg;base64"));
        }
    }

    // Cancel a slow streaming response, then verify the next turn still works.
    sender
        .send_text("慢请求", true)
        .await
        .expect("send slow request");
    let _request3 = next_request(&mut requests).await;
    let partial = next_event(&mut events).await;
    assert!(matches!(
        partial,
        RealtimeEvent::TextDelta { ref delta, .. } if delta == "partial"
    ));
    sender.cancel_response().await.expect("cancel response");

    sender
        .send_text("恢复请求", true)
        .await
        .expect("send recovery request");
    let request4 = next_request(&mut requests).await;
    let body4: Value = serde_json::from_str(&request4.body).expect("request4 json");
    assert!(body4.to_string().contains("恢复请求"));

    let mut recovery_deltas = Vec::new();
    let mut recovery_done = String::new();
    loop {
        match next_event(&mut events).await {
            RealtimeEvent::TextDelta { delta, .. } => recovery_deltas.push(delta),
            RealtimeEvent::TextDone { text, .. } => recovery_done = text,
            RealtimeEvent::ResponseDone { response_id, .. } => {
                assert_eq!(response_id.as_deref(), Some("resp_4"));
                break;
            }
            other => panic!("unexpected recovery event: {other:?}"),
        }
    }
    assert_eq!(recovery_deltas, vec!["恢".to_owned(), "复".to_owned()]);
    assert_eq!(recovery_done, "恢复");
    let _ = sender.close().await;
}

async fn spawn_scripted_server(responses: Vec<String>) -> (u16, mpsc::Receiver<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind scripted listener");
    let port = listener.local_addr().expect("local addr").port();
    let (request_tx, request_rx) = mpsc::channel::<CapturedRequest>(16);
    tokio::spawn(async move {
        let mut index = 0usize;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            if let Some(request) = read_request(&mut stream).await {
                let _ = request_tx.send(request).await;
            }
            let body = responses
                .get(index)
                .cloned()
                .unwrap_or_else(|| text_sse(&["ok"]));
            index += 1;
            write_sse_response(&mut stream, &body).await;
        }
    });
    (port, request_rx)
}

fn single_tool_session() -> RealtimeSessionConfig {
    RealtimeSessionConfig {
        modalities: vec![RealtimeModality::Text],
        instructions: Some("You are a test desktop assistant.".to_owned()),
        voice: None,
        input_audio_format: None,
        vad_mode: VadMode::SemanticVad,
        tools: vec![ToolDefinition {
            name: "desktop_click".to_owned(),
            description: "click a point".to_owned(),
            parameters: json!({"type": "object", "properties": {"x": {"type": "number"}}}),
        }],
    }
}

/// Minimal structurally-valid JPEG declaring the given pixel size so
/// `dive_core::jpeg_dimensions` can annotate image captions.
fn tiny_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8];
    bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
    bytes.extend_from_slice(&[0u8; 14]);
    bytes.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x45]);
    bytes.extend_from_slice(&[0u8; 67]);
    bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B]);
    bytes.push(8);
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.push(1);
    bytes.extend_from_slice(&[0x01, 0x11, 0x00]);
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_request_options_one_shot_overrides_notes_and_cancel() {
    let (port, mut requests) = spawn_scripted_server(vec![
        text_sse(&["一"]),
        text_sse(&["二"]),
        text_sse(&["三"]),
        text_sse(&["四"]),
        text_sse(&["五"]),
    ])
    .await;
    let provider = provider_for(port);
    let connection = provider
        .connect(single_tool_session())
        .await
        .expect("connect");
    let (sender, mut events): (RealtimeSender, _) = connection.split();

    // 1) One-shot overrides: thinking enabled, tools omitted, note appended.
    sender
        .set_next_request_options(NextRequestOptions {
            thinking: Some("enabled".to_owned()),
            disable_tools: true,
            observation_note: Some("任务板：步骤 1/3".to_owned()),
            extra_images: Vec::new(),
        })
        .await
        .expect("set options");
    sender.send_text("收尾", true).await.expect("send text");
    let request1 = next_request(&mut requests).await;
    let body1: Value = serde_json::from_str(&request1.body).expect("request1 json");
    assert_eq!(body1["thinking"]["type"], "enabled");
    assert!(body1.get("tools").is_none());
    let messages1 = body1["messages"].as_array().expect("messages1");
    assert_eq!(messages1[0]["role"], "system");
    assert_eq!(messages1[0]["content"], "You are a test desktop assistant.");
    let last1 = messages1.last().expect("last1");
    assert_eq!(last1["role"], "user");
    assert_eq!(last1["content"], "收尾\n\n任务板：步骤 1/3");
    collect_until_response_done(&mut events).await;

    // 2) Next request reverts to the provider default: thinking disabled,
    //    tools restored, no stale observation note.
    sender.send_text("正常", true).await.expect("send text");
    let request2 = next_request(&mut requests).await;
    let body2: Value = serde_json::from_str(&request2.body).expect("request2 json");
    assert_eq!(body2["thinking"]["type"], "disabled");
    assert_eq!(body2["tools"][0]["function"]["name"], "desktop_click");
    let messages2 = body2["messages"].as_array().expect("messages2");
    assert_eq!(
        messages2[0], messages1[0],
        "system message must stay identical across requests"
    );
    let last2 = messages2.last().expect("last2");
    assert_eq!(last2["role"], "user");
    assert_eq!(last2["content"], "正常");
    collect_until_response_done(&mut events).await;

    // 3) CancelResponse drops unconsumed one-shot options.
    sender
        .set_next_request_options(NextRequestOptions {
            thinking: Some("enabled".to_owned()),
            disable_tools: true,
            observation_note: Some("不应出现".to_owned()),
            extra_images: Vec::new(),
        })
        .await
        .expect("set options");
    sender.cancel_response().await.expect("cancel");
    sender.send_text("取消后", true).await.expect("send text");
    let request3 = next_request(&mut requests).await;
    let body3: Value = serde_json::from_str(&request3.body).expect("request3 json");
    assert_eq!(body3["thinking"]["type"], "disabled");
    assert_eq!(body3["tools"][0]["function"]["name"], "desktop_click");
    let messages3 = body3["messages"].as_array().expect("messages3");
    let last3 = messages3.last().expect("last3");
    assert_eq!(last3["content"], "取消后");
    assert!(!body3.to_string().contains("不应出现"));
    collect_until_response_done(&mut events).await;

    // 4) Non-triggering SendText does not consume pending options; the next
    //    triggering SendText receives them.
    sender
        .set_next_request_options(NextRequestOptions {
            thinking: Some("enabled".to_owned()),
            disable_tools: false,
            observation_note: Some("任务板：最后一轮".to_owned()),
            extra_images: Vec::new(),
        })
        .await
        .expect("set options");
    sender
        .send_text("预热", false)
        .await
        .expect("send non-trigger");
    no_request_within(&mut requests, 150).await;
    sender.send_text("正式", true).await.expect("send trigger");
    let request4 = next_request(&mut requests).await;
    let body4: Value = serde_json::from_str(&request4.body).expect("request4 json");
    assert_eq!(body4["thinking"]["type"], "enabled");
    let messages4 = body4["messages"].as_array().expect("messages4");
    assert_eq!(messages4[0]["content"], "You are a test desktop assistant.");
    let user_texts4: Vec<&str> = messages4
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(user_texts4.contains(&"预热"));
    assert!(user_texts4.contains(&"正式\n\n任务板：最后一轮"));
    collect_until_response_done(&mut events).await;
    let _ = sender.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observation_note_without_screenshot_and_reasoning_content_lifecycle() {
    let (port, mut requests) = spawn_scripted_server(vec![
        sse_body(&[
            json!({"choices":[{"delta":{"reasoning_content":"隐藏思考A"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_9","function":{"name":"desktop_click","arguments":"{\"x\":1}"}}]}}]}),
        ]),
        sse_body(&[
            json!({"choices":[{"delta":{"reasoning_content":"隐藏思考B"}}]}),
            json!({"choices":[{"delta":{"content":"完成"}}]}),
        ]),
        text_sse(&["下一轮"]),
    ])
    .await;
    let provider = provider_for(port);
    let connection = provider
        .connect(single_tool_session())
        .await
        .expect("connect");
    let (sender, mut events): (RealtimeSender, _) = connection.split();

    // Turn 1: reasoning_content arrives before tool_calls; it must never be
    // emitted as TextDelta/TextDone.
    sender.send_text("点击按钮", true).await.expect("send text");
    let _request1 = next_request(&mut requests).await;
    let (deltas1, calls1, done1, _id1, _usage1) = collect_until_response_done(&mut events).await;
    assert!(
        deltas1.is_empty(),
        "reasoning_content must not be emitted as TextDelta"
    );
    assert!(
        done1.is_empty(),
        "reasoning-only response must not emit TextDone"
    );
    assert_eq!(calls1.len(), 1);
    assert_eq!(calls1[0].call_id, "call_9");
    assert_eq!(calls1[0].name, "desktop_click");

    // Same-turn tool output with a transient observation note and no fresh
    // screenshot: note is delivered as a plain text user message, and the
    // same-turn assistant tool-call message keeps its reasoning_content.
    sender
        .set_next_request_options(NextRequestOptions {
            thinking: None,
            disable_tools: false,
            observation_note: Some("收尾提示：请直接回答，不要再调用工具".to_owned()),
            extra_images: Vec::new(),
        })
        .await
        .expect("set options");
    sender
        .send_function_call_output(
            FunctionCallOutput {
                call_id: "call_9".to_owned(),
                output: "{\"ok\":true}".to_owned(),
            },
            true,
        )
        .await
        .expect("send output");
    let request2 = next_request(&mut requests).await;
    let body2: Value = serde_json::from_str(&request2.body).expect("request2 json");
    let messages2 = body2["messages"].as_array().expect("messages2");
    assert_eq!(messages2[0]["role"], "system");
    assert_eq!(messages2[0]["content"], "You are a test desktop assistant.");
    let assistant_tool = messages2
        .iter()
        .find(|message| message["role"] == "assistant" && message.get("tool_calls").is_some())
        .expect("assistant tool-call message");
    assert_eq!(assistant_tool["reasoning_content"], "隐藏思考A");
    assert!(assistant_tool["tool_calls"].is_array());
    let last2 = messages2.last().expect("last2");
    assert_eq!(last2["role"], "user");
    assert_eq!(last2["content"], "收尾提示：请直接回答，不要再调用工具");
    assert!(
        last2["content"].is_string(),
        "no-screenshot observation note must be plain text"
    );
    assert!(last2.get("image_url").is_none());
    assert_eq!(body2["thinking"]["type"], "disabled");
    assert_eq!(body2["tools"][0]["function"]["name"], "desktop_click");

    let (deltas2, calls2, done2, _id2, _usage2) = collect_until_response_done(&mut events).await;
    assert_eq!(deltas2, vec!["完成".to_owned()]);
    assert_eq!(done2, "完成");
    assert!(calls2.is_empty());

    // New user turn strips reasoning_content from every historical assistant
    // message while keeping the static system prompt and tool-call pairing.
    sender.send_text("下一轮", true).await.expect("send next");
    let request3 = next_request(&mut requests).await;
    let body3: Value = serde_json::from_str(&request3.body).expect("request3 json");
    let messages3 = body3["messages"].as_array().expect("messages3");
    for message in messages3 {
        assert!(
            message.get("reasoning_content").is_none(),
            "stale reasoning_content leaked into new turn: {message}"
        );
    }
    assert_eq!(messages3[0]["content"], "You are a test desktop assistant.");
    assert!(messages3
        .iter()
        .any(|message| { message["role"] == "assistant" && message.get("tool_calls").is_some() }));
    assert!(messages3.iter().any(|message| message["role"] == "tool"));
    let last3 = messages3.last().expect("last3");
    assert_eq!(last3["role"], "user");
    assert_eq!(last3["content"], "下一轮");
    let (deltas3, _calls3, done3, _id3, _usage3) = collect_until_response_done(&mut events).await;
    assert_eq!(deltas3, vec!["下一轮".to_owned()]);
    assert_eq!(done3, "下一轮");
    let _ = sender.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observation_note_is_appended_to_screenshot_observation_message() {
    let (port, mut requests) = spawn_scripted_server(vec![
        sse_body(&[json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"desktop_click","arguments":"{\"x\":2}"}}]}}]})]),
        text_sse(&["好"]),
    ])
    .await;
    let provider = provider_for(port);
    let connection = provider
        .connect(single_tool_session())
        .await
        .expect("connect");
    let (sender, mut events): (RealtimeSender, _) = connection.split();
    sender
        .send_image_jpeg(vec![0xFF, 0xD8, 0xFF, 0xD9])
        .await
        .expect("send image");
    sender.send_text("点击", true).await.expect("send text");
    let request1 = next_request(&mut requests).await;
    let body1: Value = serde_json::from_str(&request1.body).expect("request1 json");
    let system1 = body1["messages"][0].clone();
    let (_d1, calls1, _t1, _id1, _u1) = collect_until_response_done(&mut events).await;
    assert_eq!(calls1.len(), 1);

    sender
        .set_next_request_options(NextRequestOptions {
            thinking: None,
            disable_tools: false,
            observation_note: Some("任务板：剩余 2 步".to_owned()),
            extra_images: Vec::new(),
        })
        .await
        .expect("set options");
    sender
        .send_function_call_output(
            FunctionCallOutput {
                call_id: "call_1".to_owned(),
                output: "{\"ok\":true}".to_owned(),
            },
            true,
        )
        .await
        .expect("send output");
    let request2 = next_request(&mut requests).await;
    let body2: Value = serde_json::from_str(&request2.body).expect("request2 json");
    let messages2 = body2["messages"].as_array().expect("messages2");
    assert_eq!(messages2[0], system1, "system message must stay identical");
    let last2 = messages2.last().expect("last2");
    assert_eq!(last2["role"], "user");
    let parts = last2["content"].as_array().expect("observation parts");
    assert_eq!(
        parts[0]["text"],
        "这是操作后的最新屏幕截图，请基于最新画面判断结果并继续。\n\n任务板：剩余 2 步"
    );
    assert!(parts[1]["image_url"]["url"]
        .as_str()
        .expect("image url")
        .starts_with("data:image/jpeg;base64,"));
    collect_until_response_done(&mut events).await;
    let _ = sender.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extra_images_send_once_compress_in_history_and_redact_wire() {
    let (port, mut requests) = spawn_scripted_server(vec![
        text_sse(&["一"]),
        text_sse(&["二"]),
        text_sse(&["三"]),
    ])
    .await;
    let wire_events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let wire_capture = Arc::clone(&wire_events);
    let provider = provider_for(port).with_wire_sink(Arc::new(move |direction, value| {
        if let Ok(mut guard) = wire_capture.lock() {
            guard.push((direction.to_owned(), value.clone()));
        }
    }));
    let connection = provider
        .connect(single_tool_session())
        .await
        .expect("connect");
    let (sender, mut events): (RealtimeSender, _) = connection.split();
    let main_jpeg = tiny_jpeg(1280, 800);
    let zoom_jpeg = tiny_jpeg(760, 408);
    sender
        .send_image_jpeg(main_jpeg.clone())
        .await
        .expect("send main image");

    // One-shot options with one usable extra image and one empty entry.
    sender
        .set_next_request_options(NextRequestOptions {
            thinking: None,
            disable_tools: false,
            observation_note: Some("请看局部放大图".to_owned()),
            extra_images: vec![
                ExtraImage {
                    caption: "SoM 局部放大：色块 1".to_owned(),
                    jpeg_bytes: zoom_jpeg.clone(),
                },
                ExtraImage {
                    caption: "空图应跳过".to_owned(),
                    jpeg_bytes: Vec::new(),
                },
            ],
        })
        .await
        .expect("set options");
    sender.send_text("看这里", true).await.expect("send text");
    let request1 = next_request(&mut requests).await;
    let body1: Value = serde_json::from_str(&request1.body).expect("request1 json");
    let messages1 = body1["messages"].as_array().expect("messages1");
    assert_eq!(messages1[0]["role"], "system");
    let last1 = messages1.last().expect("last1");
    assert_eq!(last1["role"], "user");
    let parts1 = last1["content"].as_array().expect("request1 parts");
    assert_eq!(
        parts1.len(),
        4,
        "main text + main image + caption + zoom image"
    );
    let main_text = parts1[0]["text"].as_str().expect("main text");
    assert!(main_text.contains("看这里"));
    assert!(main_text.contains("请看局部放大图"));
    assert!(main_text.contains("[当前截图尺寸: 1280x800 像素"));
    assert!(main_text.contains("使用 desktop_click 的 image_xy 可直接填图上像素坐标"));
    let primary_url = parts1[1]["image_url"]["url"].as_str().expect("primary url");
    let zoom_url = parts1[3]["image_url"]["url"].as_str().expect("zoom url");
    assert!(primary_url.starts_with("data:image/jpeg;base64,"));
    assert!(zoom_url.starts_with("data:image/jpeg;base64,"));
    assert_ne!(primary_url, zoom_url);
    assert_eq!(parts1[2]["type"], "text");
    let zoom_caption = parts1[2]["text"].as_str().expect("caption");
    assert!(zoom_caption.contains("SoM 局部放大：色块 1"));
    assert!(zoom_caption.contains("[局部放大图分辨率: 760x408 像素"));
    assert!(zoom_caption.contains("仅供看清细节与核对编号"));
    assert!(zoom_caption.contains("请勿填局部图坐标"));
    assert!(zoom_caption.contains("全屏 image_xy 或工具返回的 marks 坐标"));
    assert!(
        !zoom_caption.contains("可直接填图上像素坐标"),
        "extra image caption must not tell the VLM to use local crop coordinates"
    );
    assert!(!body1.to_string().contains("空图应跳过"));
    collect_until_response_done(&mut events).await;

    // Next turn: extras are one-shot (no caption/stale note), only the main
    // image remains; the previous turn's main + zoom images are compressed out.
    sender.send_text("下一轮", true).await.expect("send next");
    let request2 = next_request(&mut requests).await;
    let body2: Value = serde_json::from_str(&request2.body).expect("request2 json");
    let messages2 = body2["messages"].as_array().expect("messages2");
    let last2 = messages2.last().expect("last2");
    let parts2 = last2["content"].as_array().expect("request2 parts");
    assert_eq!(
        parts2.len(),
        2,
        "only annotated text + main screenshot remain"
    );
    let text2 = parts2[0]["text"].as_str().expect("text2");
    assert!(text2.starts_with("下一轮"));
    assert!(!text2.contains("请看局部放大图"));
    assert_eq!(
        body2.to_string().matches("data:image/jpeg;base64,").count(),
        1
    );
    let previous_user = messages2
        .iter()
        .find(|message| message["role"] == "user")
        .expect("previous user message");
    let previous_json = previous_user.to_string();
    assert!(!previous_json.contains("data:image/jpeg"));
    assert_eq!(
        previous_json
            .matches("[previous screenshot omitted]")
            .count(),
        2,
        "both the old main image and old zoom image are omitted"
    );
    assert!(previous_json.contains("SoM 局部放大：色块 1"));
    collect_until_response_done(&mut events).await;
    let _ = sender.close().await;

    // Wire trace: every data:image URL (main + extras, all requests) is redacted.
    let entries = wire_events.lock().expect("wire events lock");
    assert!(!entries.is_empty());
    let mut redacted_count = 0usize;
    for (_, value) in entries.iter() {
        let text = value.to_string();
        assert!(!text.contains("data:image"), "raw data URL leaked: {text}");
        assert!(!text.contains("base64,"), "raw base64 leaked: {text}");
        redacted_count += text.matches("[REDACTED_MEDIA:").count();
    }
    assert!(
        redacted_count >= 3,
        "expected redacted media markers for request1 (2) and request2 (1), got {redacted_count}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extra_images_attach_to_tool_observation_and_restore_next_turn() {
    let (port, mut requests) = spawn_scripted_server(vec![
        sse_body(&[json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_z","function":{"name":"desktop_click","arguments":"{\"x\":1}"}}]}}]})]),
        text_sse(&["好"]),
        text_sse(&["结束"]),
    ])
    .await;
    let provider = provider_for(port);
    let connection = provider
        .connect(single_tool_session())
        .await
        .expect("connect");
    let (sender, mut events): (RealtimeSender, _) = connection.split();
    sender
        .send_image_jpeg(tiny_jpeg(1280, 800))
        .await
        .expect("send main image");
    sender.send_text("点击", true).await.expect("send text");
    let _request1 = next_request(&mut requests).await;
    let (_d1, calls1, _t1, _id1, _u1) = collect_until_response_done(&mut events).await;
    assert_eq!(calls1.len(), 1);

    sender
        .set_next_request_options(NextRequestOptions {
            thinking: None,
            disable_tools: false,
            observation_note: Some("局部放大见附图".to_owned()),
            extra_images: vec![ExtraImage {
                caption: "放大图 A".to_owned(),
                jpeg_bytes: tiny_jpeg(760, 408),
            }],
        })
        .await
        .expect("set options");
    sender
        .send_function_call_output(
            FunctionCallOutput {
                call_id: "call_z".to_owned(),
                output: "{\"ok\":true}".to_owned(),
            },
            true,
        )
        .await
        .expect("send output");
    let request2 = next_request(&mut requests).await;
    let body2: Value = serde_json::from_str(&request2.body).expect("request2 json");
    let messages2 = body2["messages"].as_array().expect("messages2");
    assert_eq!(messages2[0]["role"], "system");
    assert_eq!(messages2[0]["content"], "You are a test desktop assistant.");
    let last2 = messages2.last().expect("last2");
    assert_eq!(last2["role"], "user");
    let parts2 = last2["content"].as_array().expect("observation parts");
    assert_eq!(
        parts2.len(),
        4,
        "observation text + main image + extra caption + extra image"
    );
    let observation_text = parts2[0]["text"].as_str().expect("observation text");
    assert!(observation_text.contains("这是操作后的最新屏幕截图"));
    assert!(observation_text.contains("局部放大见附图"));
    assert!(observation_text.contains("[当前截图尺寸: 1280x800 像素"));
    assert!(observation_text.contains("使用 desktop_click 的 image_xy 可直接填图上像素坐标"));
    assert!(parts2[1]["image_url"]["url"]
        .as_str()
        .expect("main url")
        .starts_with("data:image/jpeg;base64,"));
    assert_eq!(parts2[2]["type"], "text");
    let zoom_caption = parts2[2]["text"].as_str().expect("caption");
    assert!(zoom_caption.contains("放大图 A"));
    assert!(zoom_caption.contains("[局部放大图分辨率: 760x408 像素"));
    assert!(zoom_caption.contains("仅供看清细节与核对编号"));
    assert!(zoom_caption.contains("请勿填局部图坐标"));
    assert!(zoom_caption.contains("全屏 image_xy 或工具返回的 marks 坐标"));
    assert!(
        !zoom_caption.contains("可直接填图上像素坐标"),
        "extra observation image caption must not advertise local crop coordinates"
    );
    assert!(parts2[3]["image_url"]["url"]
        .as_str()
        .expect("zoom url")
        .starts_with("data:image/jpeg;base64,"));
    assert_eq!(
        body2.to_string().matches("data:image/jpeg;base64,").count(),
        2
    );
    collect_until_response_done(&mut events).await;

    // Following user turn drops the one-shot extras again.
    sender.send_text("结束", true).await.expect("send end");
    let request3 = next_request(&mut requests).await;
    let body3: Value = serde_json::from_str(&request3.body).expect("request3 json");
    let messages3 = body3["messages"].as_array().expect("messages3");
    let parts3 = messages3.last().expect("last3")["content"]
        .as_array()
        .expect("parts3");
    assert_eq!(parts3.len(), 2);
    assert!(!parts3.iter().any(|part| part["text"]
        .as_str()
        .is_some_and(|text| text.contains("放大图 A"))));
    assert_eq!(
        body3.to_string().matches("data:image/jpeg;base64,").count(),
        1
    );
    collect_until_response_done(&mut events).await;
    let _ = sender.close().await;
}

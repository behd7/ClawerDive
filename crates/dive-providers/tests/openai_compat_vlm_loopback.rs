use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dive_core::config::{RealtimeProviderConfig, VadMode};
use dive_core::secret::SecretString;
use dive_providers::openai_compat::OpenAiCompatVlmProvider;
use dive_providers::realtime::{
    FunctionCallOutput, RealtimeEvent, RealtimeModality, RealtimeProvider, RealtimeSender,
    RealtimeSessionConfig, TokenUsage, ToolDefinition,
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

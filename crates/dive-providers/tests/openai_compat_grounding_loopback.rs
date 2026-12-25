//! Loopback integration tests for the OpenAI-compatible grounding provider.
//!
//! All HTTP traffic targets a `127.0.0.1` mock server; no external endpoint
//! is ever contacted.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use dive_core::config::GroundingProviderConfig;
use dive_core::secret::SecretString;
use dive_providers::openai_compat::OpenAiCompatGroundingProvider;
use dive_providers::{
    GroundingBBox, GroundingProvider, GroundingRequest, NormalizedPoint, ProviderError,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const FAKE_API_KEY: &str = "sk-fake-grounding-loopback-key";
const IMAGE_BYTES: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0xFF, 0xD9,
];

struct CapturedRequest {
    head: String,
    body: String,
}

struct MockResponse {
    status_line: &'static str,
    body: String,
    delay: Option<Duration>,
}

impl MockResponse {
    fn json(status_line: &'static str, body: Value) -> Self {
        Self {
            status_line,
            body: serde_json::to_string(&body).expect("serialize mock body"),
            delay: None,
        }
    }

    fn delayed(delay: Duration) -> Self {
        Self {
            status_line: "200 OK",
            body: String::new(),
            delay: Some(delay),
        }
    }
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

async fn write_response(stream: &mut TcpStream, status_line: &str, body: &str) {
    let header = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn spawn_mock_server(responses: Vec<MockResponse>) -> (u16, mpsc::Receiver<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let port = listener.local_addr().expect("local addr").port();
    let (request_tx, request_rx) = mpsc::channel::<CapturedRequest>(16);
    let responses = Arc::new(responses);
    let counter = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let request_tx = request_tx.clone();
            let responses = Arc::clone(&responses);
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                if let Some(request) = read_request(&mut stream).await {
                    let _ = request_tx.send(request).await;
                }
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let exhausted = MockResponse {
                    status_line: "500 Internal Server Error",
                    body: r#"{"error":{"message":"mock responses exhausted"}}"#.to_owned(),
                    delay: None,
                };
                let response = responses.get(index).unwrap_or(&exhausted);
                if let Some(delay) = response.delay {
                    tokio::time::sleep(delay).await;
                }
                write_response(&mut stream, response.status_line, &response.body).await;
            });
        }
    });
    (port, request_rx)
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

fn provider_for(port: u16) -> OpenAiCompatGroundingProvider {
    OpenAiCompatGroundingProvider::new(
        "dashscope_gui".to_owned(),
        GroundingProviderConfig {
            kind: "openai_compat_grounding".to_owned(),
            base_url: format!("http://127.0.0.1:{port}/compatible-mode/v1"),
            api_key: SecretString::new(FAKE_API_KEY),
            model: "gui-plus-test".to_owned(),
            coord_scale: 1000,
            thinking: Some("disabled".to_owned()),
            session_header: Some("x-opencode-session".to_owned()),
        },
    )
}

fn sample_request() -> GroundingRequest {
    GroundingRequest {
        image_jpeg: IMAGE_BYTES.to_vec(),
        image_width: 1920,
        image_height: 1080,
        target_description: "浏览器右上角的关闭按钮".to_owned(),
        window_context: Some("Chrome - 设置".to_owned()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grounding_request_format_and_result_parsing() {
    let response1 = MockResponse::json(
        "200 OK",
        json!({
            "id": "chatcmpl-ground-1",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": "{\"found\":true,\"point\":[512,300],\"bbox\":[480,280,544,320],\"confidence\":0.93}"
                }
            }],
            "usage": {
                "prompt_tokens": 50,
                "completion_tokens": 5,
                "total_tokens": 55,
                "prompt_cache_hit_tokens": 12
            }
        }),
    );
    let response2 = MockResponse::json(
        "200 OK",
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "```json\n{\"bbox_2d\":[100,100,300,260]}\n```"}
                    ]
                }
            }]
        }),
    );
    let (port, mut requests) = spawn_mock_server(vec![response1, response2]).await;
    let provider = provider_for(port);

    let result = provider
        .ground(&sample_request())
        .await
        .expect("grounding result");
    let request1 = next_request(&mut requests).await;

    assert!(request1
        .head
        .starts_with("POST /compatible-mode/v1/chat/completions HTTP/1.1"));
    let lower_head = request1.head.to_ascii_lowercase();
    assert!(lower_head.contains(&format!("authorization: bearer {FAKE_API_KEY}")));
    let session1 = header_value(&request1.head, "x-opencode-session")
        .expect("session header present on grounding request");
    assert!(!session1.is_empty());
    assert!(session1.starts_with("sess-"));
    let body: Value = serde_json::from_str(&request1.body).expect("request body json");
    assert_eq!(body["model"], "gui-plus-test");
    assert_eq!(body["stream"].as_bool(), Some(false));
    assert_eq!(body["temperature"].as_f64(), Some(0.0));
    assert_eq!(body["max_tokens"].as_u64(), Some(256));
    assert_eq!(body["thinking"]["type"], "disabled");
    let messages = body["messages"].as_array().expect("messages array");
    assert_eq!(messages[0]["role"], "system");
    assert!(messages[0]["content"]
        .as_str()
        .expect("system prompt")
        .contains("1000"));
    assert_eq!(messages[1]["role"], "user");
    let parts = messages[1]["content"]
        .as_array()
        .expect("user content parts");
    assert_eq!(parts[0]["type"], "text");
    let user_text = parts[0]["text"].as_str().expect("user text");
    assert!(user_text.contains("浏览器右上角的关闭按钮"));
    assert!(user_text.contains("Chrome - 设置"));
    assert_eq!(parts[1]["type"], "image_url");
    let data_url = format!("data:image/jpeg;base64,{}", STANDARD.encode(IMAGE_BYTES));
    assert_eq!(
        parts[1]["image_url"]["url"].as_str().expect("image url"),
        data_url
    );

    assert_eq!(result.point, NormalizedPoint { x: 512.0, y: 300.0 });
    assert_eq!(
        result.bbox,
        Some(GroundingBBox {
            x_min: 480.0,
            y_min: 280.0,
            x_max: 544.0,
            y_max: 320.0
        })
    );
    assert_eq!(result.coord_scale, 1000.0);
    assert!((result.confidence - 0.93).abs() < 1e-9);
    assert!(result
        .raw_text
        .as_deref()
        .is_some_and(|text| text.contains("found")));
    let usage = result.usage.expect("usage");
    assert_eq!(usage.prompt_tokens, Some(50));
    assert_eq!(usage.completion_tokens, Some(5));
    assert_eq!(usage.total_tokens, Some(55));
    assert_eq!(usage.cached_tokens, Some(12));

    // Segmented content + markdown fence + bbox-only center + default confidence.
    let result2 = provider
        .ground(&sample_request())
        .await
        .expect("second result");
    let request2 = next_request(&mut requests).await;
    let session2 = header_value(&request2.head, "x-opencode-session")
        .expect("session header present on second grounding request");
    assert_eq!(
        session2, session1,
        "grounding session header must stay stable across requests"
    );
    assert_eq!(result2.point, NormalizedPoint { x: 200.0, y: 180.0 });
    assert_eq!(
        result2.bbox,
        Some(GroundingBBox {
            x_min: 100.0,
            y_min: 100.0,
            x_max: 300.0,
            y_max: 260.0
        })
    );
    assert!((result2.confidence - 0.8).abs() < 1e-9);
    assert_eq!(result2.usage, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grounding_wire_trace_is_sanitized() {
    let response = MockResponse::json(
        "200 OK",
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "{\"found\":true,\"point\":[42,64],\"confidence\":0.9}"
                }
            }],
            "usage": {"prompt_tokens": 9, "total_tokens": 9}
        }),
    );
    let (port, mut requests) = spawn_mock_server(vec![response]).await;
    let wire_events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let wire_capture = Arc::clone(&wire_events);
    let provider =
        provider_for(port).with_wire_sink(Arc::new(move |direction: &str, value: &Value| {
            if let Ok(mut guard) = wire_capture.lock() {
                guard.push((direction.to_owned(), value.clone()));
            }
        }));
    let result = provider
        .ground(&sample_request())
        .await
        .expect("grounding result");
    assert_eq!(result.point, NormalizedPoint { x: 42.0, y: 64.0 });
    let _ = next_request(&mut requests).await;

    let events = wire_events.lock().expect("wire events lock");
    assert!(events.iter().any(|(direction, _)| direction == "request"));
    assert!(events
        .iter()
        .any(|(direction, value)| direction == "response" && value.to_string().contains("point")));
    for (_, value) in events.iter() {
        let text = value.to_string();
        assert!(!text.contains(FAKE_API_KEY), "wire trace leaked API key");
        assert!(
            !text.contains("data:image/jpeg;base64,"),
            "wire trace leaked image bytes"
        );
    }
    let request_trace = events
        .iter()
        .find(|(direction, _)| direction == "request")
        .expect("request wire trace")
        .1
        .to_string();
    assert!(request_trace.contains("[REDACTED_MEDIA:"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grounding_http_errors_are_redacted_and_truncated() {
    let long_message = format!("{}{FAKE_API_KEY}{}", "A".repeat(400), "B".repeat(400));
    let responses = vec![
        MockResponse::json(
            "401 Unauthorized",
            json!({"error": {"code": "invalid_api_key", "message": format!("invalid api key: {FAKE_API_KEY}")}}),
        ),
        MockResponse::json(
            "500 Internal Server Error",
            json!({"error": {"code": "internal_error", "message": long_message}}),
        ),
    ];
    let (port, mut requests) = spawn_mock_server(responses).await;
    let provider = provider_for(port);

    let error = provider
        .ground(&sample_request())
        .await
        .expect_err("401 must fail");
    assert!(matches!(error, ProviderError::Authentication(_)));
    let message = error.to_string();
    assert!(!message.contains(FAKE_API_KEY));
    assert!(message.contains("[REDACTED]"));
    let _ = next_request(&mut requests).await;

    let error = provider
        .ground(&sample_request())
        .await
        .expect_err("500 must fail");
    assert!(matches!(error, ProviderError::Connection(_)));
    let message = error.to_string();
    assert!(!message.contains(FAKE_API_KEY));
    assert!(message.contains("500"));
    assert!(
        message.chars().count() <= 600,
        "error message must be truncated to 600 chars"
    );
    let _ = next_request(&mut requests).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grounding_slow_response_times_out() {
    let (port, mut requests) =
        spawn_mock_server(vec![MockResponse::delayed(Duration::from_secs(8))]).await;
    let provider = provider_for(port).with_timeout(Duration::from_millis(300));
    let started = Instant::now();
    let error = provider
        .ground(&sample_request())
        .await
        .expect_err("slow response must time out");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(error, ProviderError::Connection(_)));
    let _ = next_request(&mut requests).await;
}

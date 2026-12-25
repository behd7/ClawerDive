use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use dive_core::config::{RealtimeProviderConfig, VadMode};
use dive_core::secret::SecretString;
use dive_providers::dashscope::protocol::{encode_session_update, sanitize_wire_json};
use dive_providers::realtime::{
    FunctionCallOutput, RealtimeEvent, RealtimeModality, RealtimeSessionConfig, ToolDefinition,
};
use dive_providers::{DashScopeRealtimeProvider, RealtimeProvider};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_hdr_async, WebSocketStream};

const FAKE_API_KEY: &str = "sk-loopback-fake-key-do-not-leak";
const FAKE_WORKSPACE_ID: &str = "ws-loopback-fake-workspace";
const FAKE_MODEL: &str = "qwen-loopback-test-model";

type ServerWs = WebSocketStream<TcpStream>;

async fn next_message(ws: &mut ServerWs) -> Message {
    tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for WebSocket message")
        .expect("WebSocket stream ended unexpectedly")
        .expect("WebSocket receive error")
}

async fn next_json(ws: &mut ServerWs) -> Value {
    match next_message(ws).await {
        Message::Text(text) => serde_json::from_str(text.as_str()).expect("valid JSON text"),
        other => panic!("expected text frame, got {other:?}"),
    }
}

async fn send_json(ws: &mut ServerWs, value: Value) {
    ws.send(Message::text(value.to_string()))
        .await
        .expect("send JSON frame");
}

async fn recv_event(events: &mut dive_providers::RealtimeEventStream) -> RealtimeEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("timed out waiting for provider event")
        .expect("provider event stream ended")
}

fn loopback_provider(endpoint: String) -> DashScopeRealtimeProvider {
    DashScopeRealtimeProvider::new(
        "dashscope_loopback".to_owned(),
        RealtimeProviderConfig {
            kind: "qwen_omni_realtime".to_owned(),
            workspace_id: Some(SecretString::new(FAKE_WORKSPACE_ID)),
            api_key: SecretString::new(FAKE_API_KEY),
            endpoint,
            model: FAKE_MODEL.to_owned(),
            vad_mode: Some(VadMode::SemanticVad),
            voice: Some("Cherry".to_owned()),
            thinking: None,
            session_header: None,
        },
    )
}

fn loopback_session() -> RealtimeSessionConfig {
    RealtimeSessionConfig {
        modalities: vec![RealtimeModality::Text, RealtimeModality::Audio],
        instructions: Some("Use desktop tools carefully.".to_owned()),
        voice: Some("Cherry".to_owned()),
        input_audio_format: None,
        vad_mode: VadMode::SemanticVad,
        tools: vec![ToolDefinition {
            name: "desktop_click".to_owned(),
            description: "Click a UI target".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"target": {"type": "string"}},
                "required": ["target"]
            }),
        }],
    }
}

#[tokio::test]
async fn loopback_dashscope_session_full_duplex_flow() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener address");

    let captured_request: Arc<Mutex<(String, String)>> =
        Arc::new(Mutex::new((String::new(), String::new())));
    let captured_for_server = Arc::clone(&captured_request);

    let jpeg_bytes = vec![0xFFu8, 0xD8, 1, 2, 3, 0xFF, 0xD9];
    let pcm_bytes = vec![10u8, 20, 30, 40, 50, 60];
    let expected_jpeg = jpeg_bytes.clone();
    let expected_pcm = pcm_bytes.clone();

    let server = tokio::spawn(async move {
        let (tcp, _peer) = listener.accept().await.expect("accept tcp");
        let mut ws = accept_hdr_async(
            tcp,
            move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                let authorization = req
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let uri = req.uri().to_string();
                match captured_for_server.lock() {
                    Ok(mut slot) => *slot = (authorization, uri),
                    Err(_) => panic!("captured request mutex poisoned"),
                }
                Ok(resp)
            },
        )
        .await
        .expect("complete WebSocket upgrade");

        // 1. Initial session.update must arrive immediately after connect.
        let initial = next_json(&mut ws).await;
        assert_eq!(initial["type"], "session.update");
        assert_eq!(
            initial["session"]["turn_detection"],
            json!({"type": "semantic_vad"})
        );
        assert_eq!(initial["session"]["input_audio_format"], "pcm");
        assert_eq!(
            initial["session"]["tools"][0]["function"]["name"],
            "desktop_click"
        );

        send_json(
            &mut ws,
            json!({"type": "session.created", "session": {"id": "sess_loop"}}),
        )
        .await;
        send_json(
            &mut ws,
            json!({"type": "session.updated", "session": {"id": "sess_loop"}}),
        )
        .await;

        // 2. Uploads: JPEG frame, PCM audio, text item + response.create.
        let image = next_json(&mut ws).await;
        assert_eq!(image["type"], "input_image_buffer.append");
        assert_eq!(
            STANDARD
                .decode(image["image"].as_str().expect("image base64"))
                .expect("valid image base64"),
            expected_jpeg
        );

        let audio = next_json(&mut ws).await;
        assert_eq!(audio["type"], "input_audio_buffer.append");
        assert_eq!(
            STANDARD
                .decode(audio["audio"].as_str().expect("audio base64"))
                .expect("valid audio base64"),
            expected_pcm
        );

        let text_item = next_json(&mut ws).await;
        assert_eq!(text_item["type"], "conversation.item.create");
        assert_eq!(text_item["item"]["role"], "user");
        assert_eq!(text_item["item"]["content"][0]["text"], "请点击确定按钮");

        let response_create = next_json(&mut ws).await;
        assert_eq!(response_create["type"], "response.create");

        // 3. Push downstream events.
        send_json(
            &mut ws,
            json!({
                "type": "response.text.delta",
                "delta": "好的",
                "response_id": "resp_1",
                "extra_ignored": true
            }),
        )
        .await;
        send_json(
            &mut ws,
            json!({
                "type": "response.text.done",
                "text": "好的，我来点击。",
                "response_id": "resp_1"
            }),
        )
        .await;
        send_json(
            &mut ws,
            json!({
                "type": "response.audio.delta",
                "delta": STANDARD.encode([7u8, 8, 9]),
                "response_id": "resp_1"
            }),
        )
        .await;
        send_json(
            &mut ws,
            json!({
                "type": "response.function_call_arguments.delta",
                "call_id": "call_1",
                "name": "desktop_click",
                "delta": "{\"target\":"
            }),
        )
        .await;
        send_json(
            &mut ws,
            json!({
                "type": "response.function_call_arguments.done",
                "call_id": "call_1",
                "name": "desktop_click",
                "arguments": "{\"target\":\"确定\"}",
                "item_id": "item_1",
                "response_id": "resp_1"
            }),
        )
        .await;

        // 4. Function-call output + response.create, then response.cancel.
        let function_output = next_json(&mut ws).await;
        assert_eq!(function_output["type"], "conversation.item.create");
        assert_eq!(function_output["item"]["type"], "function_call_output");
        assert_eq!(function_output["item"]["call_id"], "call_1");
        assert_eq!(function_output["item"]["output"], "{\"clicked\":true}");

        let response_create_after_output = next_json(&mut ws).await;
        assert_eq!(response_create_after_output["type"], "response.create");

        let cancel = next_json(&mut ws).await;
        assert_eq!(cancel["type"], "response.cancel");

        // 6. Graceful close frame and server-side close reply.
        match next_message(&mut ws).await {
            Message::Close(_) => {}
            other => panic!("expected close frame, got {other:?}"),
        }
        let _ = ws.send(Message::Close(None)).await;
        let _ = ws.flush().await;
    });

    // Connect through the real local WebSocket server.
    let provider = loopback_provider(format!("ws://{addr}/realtime"));
    let session = loopback_session();
    let session_for_assert = encode_session_update(&session);
    let connection = provider
        .connect(session)
        .await
        .expect("connect to loopback server");
    let (sender, mut events) = connection.split();

    assert_eq!(
        recv_event(&mut events).await,
        RealtimeEvent::SessionCreated {
            session_id: Some("sess_loop".to_owned())
        }
    );
    assert_eq!(
        recv_event(&mut events).await,
        RealtimeEvent::SessionUpdated {
            session_id: Some("sess_loop".to_owned())
        }
    );

    sender
        .send_image_jpeg(jpeg_bytes)
        .await
        .expect("send image");
    sender.send_audio_pcm(pcm_bytes).await.expect("send audio");
    sender
        .send_text("请点击确定按钮", true)
        .await
        .expect("send text");

    assert_eq!(
        recv_event(&mut events).await,
        RealtimeEvent::TextDelta {
            delta: "好的".to_owned(),
            response_id: Some("resp_1".to_owned())
        }
    );
    assert_eq!(
        recv_event(&mut events).await,
        RealtimeEvent::TextDone {
            text: "好的，我来点击。".to_owned(),
            response_id: Some("resp_1".to_owned())
        }
    );
    assert_eq!(
        recv_event(&mut events).await,
        RealtimeEvent::AudioDelta {
            pcm_bytes: vec![7, 8, 9],
            response_id: Some("resp_1".to_owned())
        }
    );
    assert_eq!(
        recv_event(&mut events).await,
        RealtimeEvent::FunctionCallArgumentsDelta {
            call_id: Some("call_1".to_owned()),
            name: Some("desktop_click".to_owned()),
            delta: "{\"target\":".to_owned()
        }
    );
    assert_eq!(
        recv_event(&mut events).await,
        RealtimeEvent::FunctionCallDone(dive_providers::FunctionCallRequest {
            call_id: "call_1".to_owned(),
            name: "desktop_click".to_owned(),
            arguments_json: "{\"target\":\"确定\"}".to_owned(),
            item_id: Some("item_1".to_owned()),
            response_id: Some("resp_1".to_owned()),
        })
    );

    sender
        .send_function_call_output(
            FunctionCallOutput {
                call_id: "call_1".to_owned(),
                output: "{\"clicked\":true}".to_owned(),
            },
            true,
        )
        .await
        .expect("send function output");
    sender.cancel_response().await.expect("cancel response");

    sender.close().await.expect("send close");
    let closed = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("timed out waiting for event stream close");
    assert_eq!(closed, None);

    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .expect("server task failed");

    let (authorization, uri) = captured_request
        .lock()
        .map(|slot| slot.clone())
        .expect("captured request lock");
    assert_eq!(authorization, format!("Bearer {FAKE_API_KEY}"));
    assert_eq!(uri, format!("/realtime?model={FAKE_MODEL}"));
    assert_eq!(session_for_assert["type"], "session.update");
}

#[test]
fn loopback_fixtures_are_sanitized() {
    // Sanity: debug JSON for the loopback provider never leaks its fake secrets.
    let provider = loopback_provider("ws://127.0.0.1:1/realtime".to_owned());
    let debug = format!("{provider:?}");
    assert!(!debug.contains(FAKE_API_KEY));
    assert!(!debug.contains(FAKE_WORKSPACE_ID));

    let sanitized = sanitize_wire_json(&json!({
        "type": "response.audio.delta",
        "delta": STANDARD.encode([1u8, 2, 3]),
        "Authorization": format!("Bearer {FAKE_API_KEY}")
    }));
    assert_eq!(sanitized["delta"], "[REDACTED_MEDIA:4_chars]");
    assert_eq!(sanitized["Authorization"], "[REDACTED]");
}

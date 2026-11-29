#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

//! Mock of the Claude Messages API: answers each POST /v1/messages with the next scripted SSE
//! response (or HTTP error) and records every request.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct Recorded {
    pub headers: HeaderMap,
    pub body: Value,
}

pub enum Scripted {
    Sse(Vec<Value>),
    Error(u16, Value),
}

#[derive(Clone, Default)]
struct MockState {
    script: Arc<Mutex<VecDeque<Scripted>>>,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

pub struct MockClaude {
    pub base_url: String,
    state: MockState,
}

impl MockClaude {
    pub async fn start(script: Vec<Scripted>) -> Self {
        let state = MockState {
            script: Arc::new(Mutex::new(script.into())),
            requests: Arc::default(),
        };
        let app = Router::new()
            .route("/v1/messages", post(messages))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base_url: format!("http://{addr}"),
            state,
        }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.requests.lock().unwrap().clone()
    }
}

async fn messages(State(state): State<MockState>, headers: HeaderMap, body: String) -> Response {
    let body: Value = serde_json::from_str(&body).unwrap();
    state
        .requests
        .lock()
        .unwrap()
        .push(Recorded { headers, body });
    let next = state.script.lock().unwrap().pop_front();
    match next {
        Some(Scripted::Sse(events)) => {
            let text: String = events
                .iter()
                .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
                .collect();
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(text))
                .unwrap()
        }
        Some(Scripted::Error(status, body)) => Response::builder()
            .status(StatusCode::from_u16(status).unwrap())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("mock script exhausted"))
            .unwrap(),
    }
}

// ---- builders for scripted responses ----------------------------------------------------------

pub fn start() -> Value {
    json!({"type":"message_start","message":{"id":"msg_mock","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":100,"output_tokens":1}}})
}

/// An (empty-text) thinking block with a signature, as Claude Opus 5.5 sends by default.
pub fn thinking(index: u64) -> Vec<Value> {
    vec![
        json!({"type":"content_block_start","index":index,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":index,"delta":{"type":"signature_delta","signature":format!("sig-{index}")}}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

/// A text block streamed in several deltas.
pub fn text(index: u64, chunks: &[&str]) -> Vec<Value> {
    let mut v = vec![
        json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
    ];
    for c in chunks {
        v.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":c}}));
    }
    v.push(json!({"type":"content_block_stop","index":index}));
    v
}

/// A tool_use block whose input arrives in JSON fragments.
pub fn tool_use(index: u64, id: &str, name: &str, json_chunks: &[&str]) -> Vec<Value> {
    let mut v = vec![
        json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}),
    ];
    for c in json_chunks {
        v.push(json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":c}}));
    }
    v.push(json!({"type":"content_block_stop","index":index}));
    v
}

pub fn end(stop_reason: &str) -> Vec<Value> {
    vec![
        json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":{"output_tokens":20}}),
        json!({"type":"message_stop"}),
    ]
}

pub fn response(parts: Vec<Vec<Value>>, stop_reason: &str) -> Scripted {
    let mut events = vec![start()];
    for p in parts {
        events.extend(p);
    }
    events.extend(end(stop_reason));
    Scripted::Sse(events)
}

/// Text answer: thinking + text.
pub fn answer(chunks: &[&str]) -> Scripted {
    response(vec![thinking(0), text(1, chunks)], "end_turn")
}

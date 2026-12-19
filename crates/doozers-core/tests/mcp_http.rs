//! The MCP client over streamable HTTP, against the `rmcp` test server served on 127.0.0.1 behind a
//! bearer token or basic authentication check.
#![allow(missing_docs)]

#[path = "support/mcp_server.rs"]
mod mcp_server;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use doozers_core::config::Secret;
use doozers_core::mcp::{HttpAuth, HttpServer, McpToolset};
use doozers_core::net::{AddressPolicy, Cidr};
use doozers_types::{
    AgentId, ApprovalAnswer, ApprovalDecision, Block, CallContext, Error, MediaId, MediaRef,
    ToolCall, ToolCallEvent, ToolCallHandle, Toolset,
};
use futures::StreamExt;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};

use self::mcp_server::{Shared, TOOLS, TestServer, blob_store, no_input};

const TOKEN: &str = "s3cret-token";
/// Gets a 403 whose body echoes the `Authorization` header, as some servers do.
const FORBIDDEN_TOKEN: &str = "forbidden-token-123";
const WRONG_TOKEN: &str = "wrong-token-456";
const USER: &str = "doozers";
const PASSWORD: &str = "p4ss:w0rd-123";
const FORBIDDEN_PASSWORD: &str = "forbidden-pass-789";
const WRONG_PASSWORD: &str = "wrong-pass-456";
const WAIT: Duration = Duration::from_secs(10);

/// What the test server accepts in the `Authorization` header. Other requests are rejected the
/// ways real servers do: no header gets a bare 401, `forbidden` a 403 without `WWW-Authenticate`
/// that echoes the header, and any other value a 401 with `WWW-Authenticate`.
#[derive(Clone)]
struct Gate {
    accept: String,
    forbidden: String,
    challenge: &'static str,
}

impl Gate {
    fn bearer() -> Self {
        Self {
            accept: format!("Bearer {TOKEN}"),
            forbidden: format!("Bearer {FORBIDDEN_TOKEN}"),
            challenge: "Bearer",
        }
    }

    fn basic() -> Self {
        Self {
            accept: basic_header(USER, PASSWORD),
            forbidden: basic_header(USER, FORBIDDEN_PASSWORD),
            challenge: "Basic realm=\"mcp\"",
        }
    }
}

/// `Basic <base64 of user:password>`.
fn basic_header(user: &str, password: &str) -> String {
    format!("Basic {}", BASE64.encode(format!("{user}:{password}")))
}

/// Serves a fresh test server at `http://127.0.0.1:<port>/mcp`, requiring the header `gate` takes.
async fn serve(gate: Gate) -> (String, Arc<Shared>) {
    let server = TestServer::default();
    let shared = server.shared.clone();
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let router = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(gate, require));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    (url, shared)
}

async fn require(State(gate): State<Gate>, request: Request, next: Next) -> Response {
    let authorization = request.headers().get(AUTHORIZATION);
    match authorization.and_then(|value| value.to_str().ok()) {
        Some(value) if value == gate.accept => next.run(request).await,
        None => StatusCode::UNAUTHORIZED.into_response(),
        Some(value) if value == gate.forbidden => {
            (StatusCode::FORBIDDEN, format!("you sent {value}")).into_response()
        }
        Some(_) => (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, gate.challenge)],
        )
            .into_response(),
    }
}

fn server(url: &str, token: Option<&str>) -> HttpServer {
    let mut server = HttpServer::new(url.parse().unwrap(), AddressPolicy::unrestricted());
    server.auth = token.map(|token| HttpAuth::Bearer(Secret::new(token)));
    server
}

async fn call(toolset: &McpToolset, name: &str, input: Value) -> ToolCallHandle {
    let call = ToolCall {
        id: format!("toolu_{name}"),
        name: name.to_owned(),
        input,
        media: Vec::new(),
    };
    let ctx = CallContext {
        agent: AgentId::new("agent").unwrap(),
        requester: None,
        conversation: None,
    };
    toolset.call(call, ctx).await.unwrap()
}

async fn next(handle: &mut ToolCallHandle) -> Option<doozers_types::Result<ToolCallEvent>> {
    tokio::time::timeout(WAIT, handle.events.next())
        .await
        .expect("timed out waiting for a call event")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_right_token_lists_calls_and_cancels() {
    let (url, shared) = serve(Gate::bearer()).await;
    let (_dir, blobs) = blob_store().await;
    let toolset = McpToolset::connect_http("remote", &server(&url, Some(TOKEN)), blobs)
        .await
        .unwrap();

    let tools = toolset.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, TOOLS);

    let mut steps = call(
        &toolset,
        "progress_steps",
        json!({"steps": 2, "gated": true}),
    )
    .await;
    for step in [1.0, 2.0] {
        assert!(
            matches!(
                next(&mut steps).await,
                Some(Ok(ToolCallEvent::Progress { progress, .. })) if progress == step
            ),
            "progress {step}"
        );
        shared.gate.add_permits(1);
    }
    assert_eq!(
        next(&mut steps).await.unwrap().unwrap(),
        ToolCallEvent::Result {
            content: vec![Block::Text {
                text: "done".to_owned()
            }],
            is_error: false,
        }
    );
    assert!(next(&mut steps).await.is_none());

    let mut hang = call(&toolset, "hang", no_input()).await;
    assert!(matches!(
        next(&mut hang).await,
        Some(Ok(ToolCallEvent::Progress { .. }))
    ));
    drop(hang);
    tokio::time::timeout(WAIT, async {
        loop {
            let notified = shared.cancelled_notify.notified();
            if *shared.cancelled.lock().unwrap() == 1 {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("the server never saw the cancellation");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_reaches_the_call_whose_stream_it_came_on() {
    let (url, _shared) = serve(Gate::bearer()).await;
    let (_dir, blobs) = blob_store().await;
    let toolset = McpToolset::connect_http("remote", &server(&url, Some(TOKEN)), blobs)
        .await
        .unwrap();
    // Another call is running, but the question comes on the stream of the one that asks.
    let mut hang = call(&toolset, "hang", no_input()).await;
    assert!(matches!(
        next(&mut hang).await,
        Some(Ok(ToolCallEvent::Progress { .. }))
    ));
    let mut ask = call(&toolset, "ask", no_input()).await;
    let Some(Ok(ToolCallEvent::ApprovalRequest { id, message, .. })) = next(&mut ask).await else {
        panic!("expected an approval request");
    };
    assert_eq!(message, "Your name?");
    let decision = ApprovalDecision::Approve {
        content: Some(json!({"name": "Ada"})),
    };
    ask.answers
        .send(ApprovalAnswer { id, decision })
        .await
        .unwrap();
    assert_eq!(
        next(&mut ask).await.unwrap().unwrap(),
        ToolCallEvent::Result {
            content: vec![Block::Text {
                text: r#"Accept {"name":"Ada"}"#.to_owned()
            }],
            is_error: false,
        }
    );
    drop(hang);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_server_takes_no_media_inputs() {
    let (url, _shared) = serve(Gate::bearer()).await;
    let (_dir, blobs) = blob_store().await;
    let toolset = McpToolset::connect_http("remote", &server(&url, Some(TOKEN)), blobs)
        .await
        .unwrap();
    let media = MediaRef {
        id: MediaId::from_digest([1; 32]),
        media_type: "image/png".to_owned(),
        size: 5,
        name: None,
    };
    let call = ToolCall {
        id: "toolu_1".to_owned(),
        name: "echo".to_owned(),
        input: json!({"text": {"$media": media.id.as_str()}}),
        media: vec![media],
    };
    let ctx = CallContext {
        agent: AgentId::new("agent").unwrap(),
        requester: None,
        conversation: None,
    };
    match toolset.call(call, ctx).await {
        Err(Error::InvalidRequest(message)) => assert_eq!(
            message,
            "MCP server remote: remote toolsets take no media inputs ({\"$media\": ...})"
        ),
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_or_missing_token_is_rejected() {
    let (url, _shared) = serve(Gate::bearer()).await;
    let (_dir, blobs) = blob_store().await;
    for token in [Some(WRONG_TOKEN), Some(FORBIDDEN_TOKEN), None] {
        match McpToolset::connect_http("remote", &server(&url, token), blobs.clone()).await {
            Err(Error::InvalidRequest(message)) => {
                assert!(
                    message.starts_with("MCP server remote rejected the credentials"),
                    "{message}"
                );
                if let Some(token) = token {
                    assert!(!message.contains(token), "{message}");
                }
                if token == Some(FORBIDDEN_TOKEN) {
                    // The echoed token was in the response body, and was scrubbed.
                    assert!(message.contains("you sent Bearer <redacted>"), "{message}");
                }
            }
            other => panic!("expected InvalidRequest for {token:?}, got {other:?}"),
        }
    }
}

fn basic_server(url: &str, password: Option<&str>) -> HttpServer {
    let mut server = HttpServer::new(url.parse().unwrap(), AddressPolicy::unrestricted());
    server.auth = password.map(|password| HttpAuth::Basic {
        username: USER.to_owned(),
        password: Secret::new(password),
    });
    server
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn basic_authentication_sends_the_authorization_header() {
    let (url, _shared) = serve(Gate::basic()).await;
    let (_dir, blobs) = blob_store().await;
    // The password holds a `:`, which only the user name may not.
    let toolset = McpToolset::connect_http("remote", &basic_server(&url, Some(PASSWORD)), blobs)
        .await
        .unwrap();
    let tools = toolset.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, TOOLS);
    let mut echo = call(&toolset, "echo", json!({"text": "hi"})).await;
    assert!(
        matches!(
            next(&mut echo).await,
            Some(Ok(ToolCallEvent::Result { .. }))
        ),
        "the call finishes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_or_missing_password_is_rejected() {
    let (url, _shared) = serve(Gate::basic()).await;
    let (_dir, blobs) = blob_store().await;
    for password in [Some(WRONG_PASSWORD), Some(FORBIDDEN_PASSWORD), None] {
        match McpToolset::connect_http("remote", &basic_server(&url, password), blobs.clone()).await
        {
            Err(Error::InvalidRequest(message)) => {
                assert!(
                    message.starts_with("MCP server remote rejected the credentials"),
                    "{message}"
                );
                if let Some(password) = password {
                    assert!(!message.contains(password), "{message}");
                    assert!(
                        !message.contains(&BASE64.encode(format!("{USER}:{password}"))),
                        "{message}"
                    );
                }
                if password == Some(FORBIDDEN_PASSWORD) {
                    // The echoed header was in the response body, and was scrubbed.
                    assert!(message.contains("you sent Basic <redacted>"), "{message}");
                }
            }
            other => panic!("expected InvalidRequest for {password:?}, got {other:?}"),
        }
    }
}

/// A loopback address that refuses connections for as long as the returned socket lives. The
/// socket is bound but never listened on, so no other socket can take the port.
fn refused_address() -> (socket2::Socket, std::net::SocketAddr) {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    socket
        .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let addr = socket.local_addr().unwrap().as_socket().unwrap();
    (socket, addr)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_server_is_unavailable() {
    let (_reserved, addr) = refused_address();
    let url = format!("http://{addr}/mcp");
    let (_dir, blobs) = blob_store().await;
    match McpToolset::connect_http("remote", &server(&url, Some(TOKEN)), blobs).await {
        Err(error @ Error::Unavailable { .. }) => assert!(error.is_retryable()),
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_server_cannot_connect_to_loopback_but_a_global_one_can() {
    let (url, _shared) = serve(Gate::bearer()).await;
    let (_dir, blobs) = blob_store().await;
    let message = |result: doozers_types::Result<McpToolset>| match result {
        Err(Error::InvalidRequest(message)) => message,
        other => panic!("expected InvalidRequest, got {other:?}"),
    };

    // The same server, over plain http, is refused for a user: it must use https.
    let mut user = server(&url, Some(TOKEN));
    user.addresses = AddressPolicy::user([]);
    let refused = message(McpToolset::connect_http("remote", &user, blobs.clone()).await);
    assert!(refused.contains("must use `https://`"), "{refused}");

    // Over https, the address is what is refused, and the message says how to allow it.
    let mut user = server(&url.replacen("http://", "https://", 1), Some(TOKEN));
    user.addresses = AddressPolicy::user([]);
    let refused = message(McpToolset::connect_http("remote", &user, blobs.clone()).await);
    assert!(
        refused.contains("127.0.0.1 is a loopback address"),
        "{refused}"
    );
    assert!(refused.contains("`[core] user_networks`"), "{refused}");

    // Allowing the network doesn't allow http.
    let mut user = server(&url, Some(TOKEN));
    user.addresses = AddressPolicy::user(["127.0.0.0/8".parse::<Cidr>().unwrap()]);
    let refused = message(McpToolset::connect_http("remote", &user, blobs.clone()).await);
    assert!(refused.contains("must use `https://`"), "{refused}");

    // A global server, with no policy, reaches it.
    let toolset = McpToolset::connect_http("remote", &server(&url, Some(TOKEN)), blobs)
        .await
        .unwrap();
    assert_eq!(toolset.list_tools().await.unwrap().len(), TOOLS.len());
}

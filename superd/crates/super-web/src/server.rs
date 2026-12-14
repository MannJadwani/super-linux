use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io,
    net::SocketAddr,
    path::{Component, PathBuf},
};
use super_bridge::SuperdClient;
use tokio::{
    fs,
    net::TcpListener,
    time::{self, Duration, MissedTickBehavior},
};

#[derive(Clone, Debug)]
pub struct WebConfig {
    pub bind: SocketAddr,
    pub socket: PathBuf,
    pub web_dir: PathBuf,
}

pub async fn serve(config: WebConfig) -> io::Result<()> {
    let listener = TcpListener::bind(config.bind).await?;
    axum::serve(listener, build_router(config.socket, config.web_dir)).await
}

/// This API permits every origin and grants callers the daemon's privileges.
pub fn build_router(socket: PathBuf, web_dir: PathBuf) -> Router {
    let api = Router::new()
        .route("/rpc", post(rpc).options(preflight))
        .route("/batch", post(batch).options(preflight))
        .route(
            "/health",
            get(|| async { Json(json!({"ok":true,"mode":"super-web"})) }).options(preflight),
        )
        .route("/ws", get(upgrade).options(preflight))
        .layer(axum::middleware::map_response(
            |mut response: Response| async {
                response.headers_mut().insert(
                    header::ACCESS_CONTROL_ALLOW_ORIGIN,
                    axum::http::HeaderValue::from_static("*"),
                );
                response
            },
        ))
        .with_state(socket);

    Router::new()
        .nest("/api", api)
        .route(
            "/",
            get(|State(root)| async { asset(root, "index.html".into()).await }),
        )
        .route(
            "/{*path}",
            get(|State(root), Path(path): Path<String>| async { asset(root, path.into()).await }),
        )
        .with_state(web_dir)
}

async fn preflight() -> impl IntoResponse {
    (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, OPTIONS"),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, "Content-Type"),
        ],
    )
}

fn error(message: &str) -> Value {
    json!({"status":"error","message":message})
}

fn payload(result: io::Result<Value>) -> Value {
    result.unwrap_or_else(|_| error("superd unavailable"))
}

fn response(result: io::Result<Value>) -> (StatusCode, Json<Value>) {
    let status = if result.is_ok() {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, Json(payload(result)))
}

async fn rpc(State(socket): State<PathBuf>, Json(op): Json<Value>) -> impl IntoResponse {
    response(SuperdClient::new(socket).request(op).await)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Batch {
    Array(Vec<Value>),
    Object { ops: Vec<Value> },
}

async fn run_batch(client: &SuperdClient, ops: &[Value]) -> io::Result<Value> {
    let data = client.batch(ops).await?;
    Ok(json!({"status":"ok","data":data}))
}

async fn batch(State(socket): State<PathBuf>, Json(batch): Json<Batch>) -> impl IntoResponse {
    let (Batch::Array(ops) | Batch::Object { ops }) = batch;
    response(run_batch(&SuperdClient::new(socket), &ops).await)
}

async fn upgrade(State(socket): State<PathBuf>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |stream| session(stream, socket))
}

async fn reply(client: &SuperdClient, text: &str) -> Value {
    let mut request = serde_json::from_str::<Value>(text).unwrap_or_default();
    let id = request.as_object_mut().and_then(|obj| obj.remove("id"));
    let result = if request["op"].is_string() {
        client.request(request).await
    } else if let Some(ops) = request["ops"].as_array() {
        run_batch(client, ops).await
    } else {
        Ok(error("expected op or ops"))
    };
    json!({"event":"reply","id":id,"payload":payload(result)})
}

async fn session(ws: WebSocket, socket: PathBuf) {
    let status = SuperdClient::new(&socket);
    let client = SuperdClient::new(socket);
    let mut ticks = time::interval(Duration::from_secs(1));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Keep polling status during long operations, preserving request order.
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let telemetry = async {
        loop {
            ticks.tick().await;
            let result = status.request(json!({"op":"status"})).await;
            let event = json!({"event":"telemetry","payload":payload(result)});
            if tx.send(event).await.is_err() {
                break;
            }
        }
    };
    let requests = async {
        while let Some(Ok(frame)) = stream.next().await {
            match frame {
                Message::Text(text) => {
                    if tx.send(reply(&client, &text).await).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => continue,
            }
        }
    };
    let send = async {
        while let Some(event) = rx.recv().await {
            if sink
                .send(Message::Text(event.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    };
    tokio::select! {
        _ = telemetry => {},
        _ = requests => {},
        _ = send => {},
    }
}

async fn asset(root: PathBuf, path: PathBuf) -> Result<impl IntoResponse, StatusCode> {
    if !path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let root = fs::canonicalize(root)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let file = fs::canonicalize(root.join(&path))
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !file.starts_with(root) || !fs::metadata(&file).await.is_ok_and(|m| m.is_file()) {
        return Err(StatusCode::NOT_FOUND);
    }
    let mime = match path.extension().and_then(|ext| ext.to_str()) {
        Some("wasm") => "application/wasm",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("html") => "text/html; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    };
    let bytes = fs::read(file).await.map_err(|_| StatusCode::NOT_FOUND)?;
    Ok((
        [
            ("content-type", mime),
            ("cross-origin-opener-policy", "same-origin"),
            ("cross-origin-embedder-policy", "require-corp"),
        ],
        bytes,
    ))
}

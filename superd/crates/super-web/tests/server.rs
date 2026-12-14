use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::symlink, time::Duration};
use super_web::build_router;
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixListener},
    time::timeout,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tower::ServiceExt;

fn mock() -> (TempDir, Router) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (reader, mut writer) = conn.split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let op: Value = serde_json::from_str(&line).unwrap();
                    let reply = json!({"status":"ok","data":op});
                    if writer
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    let router = build_router(socket, dir.path().join("web"));
    (dir, router)
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (parts, body) = app.clone().oneshot(req).await.unwrap().into_parts();
    (
        parts.status,
        parts.headers,
        to_bytes(body, 4096).await.unwrap().to_vec(),
    )
}

#[tokio::test]
async fn rpc_and_batch() {
    let (_dir, app) = mock();
    let a = json!({"op":"status"});
    let b = json!({"op":"file_read","path":"test"});
    let (code, headers, body) = request(&app, "POST", "/api/rpc", b.clone()).await;
    assert_eq!(code, 200);
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"status":"ok","data":b})
    );
    for input in [json!([a, b]), json!({"ops":[a,b]})] {
        let (code, _, body) = request(&app, "POST", "/api/batch", input).await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"status":"ok","data":[{"status":"ok","data":a},{"status":"ok","data":b}]})
        );
    }
}

#[tokio::test]
async fn health_preflight_and_unavailable_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let app = build_router(dir.path().join("absent"), dir.path().into());
    let (code, _, body) = request(&app, "GET", "/api/health", Value::Null).await;
    assert_eq!(code, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"ok":true,"mode":"super-web"})
    );
    for path in ["/api/rpc", "/api/batch", "/api/ws", "/api/health"] {
        let (code, h, _) = request(&app, "OPTIONS", path, Value::Null).await;
        assert_eq!(code, 204);
        assert_eq!(h["access-control-allow-origin"], "*");
        assert_eq!(h["access-control-allow-headers"], "Content-Type");
    }
    assert_eq!(
        request(&app, "POST", "/api/rpc", json!({"op":"status"}))
            .await
            .0,
        502
    );
}

#[tokio::test]
async fn static_assets_and_traversal() {
    let (dir, app) = mock();
    let root = dir.path().join("web");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("index.html"), "home").unwrap();
    fs::write(root.join("super_os.wasm"), b"\0asm").unwrap();
    fs::write(dir.path().join("private"), "secret").unwrap();
    symlink("../private", root.join("link")).unwrap();
    assert_eq!(request(&app, "GET", "/", Value::Null).await.2, b"home");
    let (code, h, body) = request(&app, "GET", "/super_os.wasm", Value::Null).await;
    assert_eq!(code, 200);
    assert_eq!(body, b"\0asm");
    assert_eq!(h["content-type"], "application/wasm");
    assert_eq!(h["cross-origin-opener-policy"], "same-origin");
    assert_eq!(h["cross-origin-embedder-policy"], "require-corp");
    for path in ["/../etc/passwd", "/%2e%2e/private", "/link"] {
        assert!(matches!(
            request(&app, "GET", path, Value::Null).await.0,
            StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND
        ));
    }
}

#[tokio::test]
async fn websocket_telemetry_and_replies() {
    let (_dir, app) = mock();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    timeout(Duration::from_secs(5), async {
        let (mut ws, _) = connect_async(format!("ws://{addr}/api/ws")).await.unwrap();
        let mut ticks = 0;
        let mut replies = 0;
        while ticks < 2 || replies < 2 {
            let frame = ws.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            match event["event"].as_str().unwrap() {
                "telemetry" => {
                    assert_eq!(
                        event["payload"],
                        json!({"status":"ok","data":{"op":"status"}})
                    );
                    ticks += 1;
                    if ticks == 1 {
                        for req in [
                            json!({"id":7,"op":"workspace_list"}),
                            json!({"id":"b","ops":[{"op":"status"}]}),
                        ] {
                            ws.send(Message::Text(req.to_string().into()))
                                .await
                                .unwrap();
                        }
                    }
                }
                "reply" => {
                    if replies == 0 {
                        assert_eq!(event["id"], 7);
                        assert_eq!(
                            event["payload"],
                            json!({"status":"ok","data":{"op":"workspace_list"}})
                        );
                    } else {
                        assert_eq!(event["id"], "b");
                        assert_eq!(
                            event["payload"],
                            json!({"status":"ok","data":[{"status":"ok","data":{"op":"status"}}]})
                        );
                    }
                    replies += 1;
                }
                _ => panic!("{event}"),
            }
        }
        ws.close(None).await.unwrap();
    })
    .await
    .unwrap();
    server.abort();
}

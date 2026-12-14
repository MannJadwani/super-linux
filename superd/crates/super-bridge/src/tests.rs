use super::*;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    time::timeout,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new(label: &str) -> Self {
        let dir = PathBuf::from(format!("test {label}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

const MOCK: &str = r#"
import json,os,sys,time
if os.path.exists("starts"):
    assert os.path.exists("exited")
with open("starts","a") as log: print(os.getpid(),file=log)
def receive():
    while True:
        line=sys.stdin.buffer.readline()
        assert line
        if line==b'\r\n': break
        if line.startswith(b'Content-Length:'): size=int(line.split(b':')[1])
    return json.loads(sys.stdin.buffer.read(size))
def reply(req,result):
    data=json.dumps(dict(jsonrpc="2.0",id=req["id"],result=result)).encode()
    sys.stdout.buffer.write(b'Content-Length: %d\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n'%len(data)+data)
    sys.stdout.buffer.flush()
init=receive()
assert init["method"]=="initialize" and "%20" in init["params"]["rootUri"]
reply(init,{"capabilities":{}})
assert receive()["method"]=="initialized"
requests=[receive() for _ in range(10)]
assert len(set(r["id"] for r in requests))==10
for req in reversed(requests):
    reply(req,dict(token=req["params"]["token"],id=req["id"],pid=os.getpid()))
stop=receive()
assert stop["method"]=="shutdown"
reply(stop,None)
assert receive()["method"]=="exit"
open("stopping","w").close()
time.sleep(.1)
open("exited","w").close()
"#;

#[tokio::test]
async fn pooled_lsp_routes_reverse_order_replies_and_exits() {
    let dir = Fixture::new("lsp");
    let pool = LspPool::new();
    pool.register(LspServerConfig::new("mock", "python3", &["-c", MOCK]));
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..10 {
        let root = if i % 2 == 0 {
            dir.0.clone()
        } else {
            dir.0.join(".")
        };
        let pool = pool.clone();
        tasks.spawn(async move {
            let result = pool
                .request("mock", root, "echo", json!({"token":i}))
                .await
                .unwrap();
            assert_eq!(result["token"], i);
            result
        });
    }
    let mut results = Vec::new();
    timeout(Duration::from_secs(5), async {
        while let Some(result) = tasks.join_next().await {
            results.push(result.unwrap());
        }
    })
    .await
    .unwrap();
    let stats = pool.stats().await;
    assert_eq!(stats.active_servers, 1);
    assert_eq!(stats.total_requests, 10);
    assert_eq!(
        fs::read_to_string(dir.0.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let mut ids = Vec::new();
    for result in results {
        assert_eq!(result["pid"], stats.servers[0].pid.unwrap());
        ids.push(result["id"].as_u64().unwrap());
    }
    ids.sort();
    assert_eq!(ids, (2..=11).collect::<Vec<_>>());
    assert_eq!(pool.reap_idle(Duration::from_secs(60)).await, 0);
    let reaper = pool.clone();
    let reaping = tokio::spawn(async move { reaper.reap_idle(Duration::ZERO).await });
    timeout(Duration::from_secs(3), async {
        while !dir.0.join("stopping").exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let mut next = tokio::task::JoinSet::new();
    for i in 0..10 {
        let pool = pool.clone();
        let root = dir.0.clone();
        next.spawn(async move {
            pool.request("mock", root, "echo", json!({"token":i}))
                .await
                .unwrap()
        });
    }
    assert_eq!(reaping.await.unwrap(), 1);
    assert!(dir.0.join("exited").exists());
    while let Some(result) = next.join_next().await {
        result.unwrap();
    }
    assert_eq!(pool.reap_idle(Duration::ZERO).await, 1);
    assert_eq!(
        fs::read_to_string(dir.0.join("starts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(pool.stats().await.active_servers, 0);
}

#[tokio::test]
async fn mcp_stdio_pipelines_on_one_connection() {
    let dir = Fixture::new("mcp");
    let path = dir.0.join("sock");
    let listener = UnixListener::bind(&path).unwrap();
    let daemon = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.split();
        let mut lines = BufReader::new(read).lines();
        for op in [
            json!({"op":"status"}),
            json!({"op":"workspace_list"}),
            json!({"op":"file_read","workspace":"a","path":"b"}),
        ] {
            let line = lines.next_line().await.unwrap().unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), op);
            if op["op"] == "status" {
                write
                    .write_all(b"{\"status\":\"ok\",\"data\":1}\n")
                    .await
                    .unwrap();
            }
        }
        write
            .write_all(b"{\"status\":\"ok\",\"data\":2}\n{\"status\":\"ok\",\"data\":3}\n")
            .await
            .unwrap();
    });
    let input=br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"super_status"}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"super_batch","arguments":{"ops":[{"op":"workspace_list"},{"op":"file_read","workspace":"a","path":"b"}]}}}
{"jsonrpc":"2.0","id":5,"method":"ping"}
"#;
    let mut out = Vec::new();
    timeout(
        Duration::from_secs(5),
        McpServer::new(path).run(&input[..], &mut out),
    )
    .await
    .unwrap()
    .unwrap();
    daemon.await.unwrap();
    let replies: Vec<Value> = std::str::from_utf8(&out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 5);
    for (i, r) in replies.iter().enumerate() {
        assert_eq!(r["jsonrpc"], "2.0");
        assert_eq!(r["id"], i + 1);
        assert!(r.get("result").is_some());
    }
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 15);
    assert!(tools.iter().any(|t| t["name"] == "super_batch"));
    let content = |i: usize| {
        serde_json::from_str::<Value>(replies[i]["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap()
    };
    assert_eq!(content(2), json!({"status":"ok","data":1}));
    assert_eq!(
        content(3),
        json!([{"status":"ok","data":2},{"status":"ok","data":3}])
    );
    assert_eq!(replies[4]["result"], json!({}));
}

#[tokio::test]
async fn reconnects_after_daemon_restart() {
    let dir = Fixture::new("restart");
    let path = dir.0.join("sock");
    let client = SuperdClient::new(&path);
    for n in 1..=2 {
        let listener = UnixListener::bind(&path).unwrap();
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            reader.read_line(&mut String::new()).await.unwrap();
            reader
                .get_mut()
                .write_all(format!("{n}\n").as_bytes())
                .await
                .unwrap();
        };
        let (_, reply) = timeout(Duration::from_secs(3), async {
            tokio::join!(server, client.request(json!({"op":"status"})))
        })
        .await
        .unwrap();
        assert_eq!(reply.unwrap(), n);
        fs::remove_file(&path).unwrap();
    }
}

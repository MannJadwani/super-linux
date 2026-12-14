use super::*;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::{sleep, timeout, Duration, Instant},
};

#[derive(Default)]
struct Traffic {
    active: AtomicUsize,
    peak: AtomicUsize,
    connections: AtomicUsize,
    requests: AtomicUsize,
}

async fn server(reply: fn(&str, Value) -> Value) -> (String, Arc<Traffic>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stats = Arc::new(Traffic::default());
    let traffic = stats.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let t = traffic.clone();
            t.connections.fetch_add(1, SeqCst);
            tokio::spawn(async move {
                let mut socket = BufReader::new(stream);
                loop {
                    let mut headers = String::new();
                    while !headers.ends_with("\r\n\r\n") {
                        if socket.read_line(&mut headers).await.unwrap_or(0) == 0 {
                            return;
                        }
                    }
                    let headers = headers.to_ascii_lowercase();
                    let len = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut body = vec![0; len];
                    socket.read_exact(&mut body).await.unwrap();
                    t.requests.fetch_add(1, SeqCst);
                    let active = t.active.fetch_add(1, SeqCst) + 1;
                    t.peak.fetch_max(active, SeqCst);
                    sleep(Duration::from_millis(3)).await;
                    let result =
                        reply(&headers, serde_json::from_slice(&body).unwrap()).to_string();
                    let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",result.len(),result);
                    t.active.fetch_sub(1, SeqCst);
                    if socket.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, stats)
}

#[derive(Default)]
struct Tools {
    calls: AtomicUsize,
    pairs: Vec<tokio::sync::Barrier>,
}
#[async_trait]
impl ToolExecutor for Tools {
    async fn execute(&self, id: &str, name: &str, args: Value) -> Result<Value, String> {
        assert_eq!(args["file"], "main.rs");
        assert!(matches!(name, "search" | "edit"));
        self.calls.fetch_add(1, SeqCst);
        if let Some(pair) = self.pairs.get(id.parse::<usize>().unwrap()) {
            pair.wait().await;
        }
        Ok(json!({"agent":id,"done":name}))
    }
    fn tool_schemas(&self) -> Vec<ToolSchema> {
        ["search", "edit"]
            .into_iter()
            .map(|name| ToolSchema {
                name: name.into(),
                description: name.into(),
                parameters: json!({"type":"object","properties":{"file":{"type":"string"}}}),
            })
            .collect()
    }
}

fn specs(n: usize) -> Vec<AgentSpec> {
    (0..n)
        .map(|i| AgentSpec {
            id: i.to_string(),
            model: "local".into(),
            system_prompt: "Code".into(),
            task: format!("Fix {i}"),
            max_turns: 2,
        })
        .collect()
}

fn openai(headers: &str, body: Value) -> Value {
    assert!(headers.starts_with("post /v1/chat/completions "));
    assert!(headers.contains("authorization: bearer test"));
    assert_eq!(body["tools"][0]["function"]["name"], "search");
    let messages = body["messages"].as_array().unwrap();
    let message = if messages.len() == 2 {
        let calls:Vec<_>=["search","edit"].iter().map(|name|json!({"id":name,"type":"function","function":{"name":name,"arguments":json!({"file":"main.rs"}).to_string()}})).collect();
        json!({"role":"assistant","content":null,"tool_calls":calls})
    } else {
        assert_eq!(messages.len(), 5);
        let id = messages[1]["content"]
            .as_str()
            .unwrap()
            .strip_prefix("Fix ")
            .unwrap();
        for (i, name) in ["search", "edit"].iter().enumerate() {
            assert!(messages[2]["tool_calls"][i]["function"]["arguments"].is_string());
            assert_eq!(messages[i + 3]["role"], "tool");
            assert_eq!(messages[i + 3]["tool_call_id"], *name);
            assert_eq!(
                messages[i + 3]["content"],
                json!({"agent":id,"done":name}).to_string()
            );
        }
        json!({"role":"assistant","content":"Fixed main.rs"})
    };
    json!({"choices":[{"message":message}],"usage":{"prompt_tokens":10,"completion_tokens":3}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swarm_500_http() {
    let (url, t) = server(openai).await;
    let tools = Arc::new(Tools {
        pairs: (0..500).map(|_| tokio::sync::Barrier::new(2)).collect(),
        ..Default::default()
    });
    let engine = SwarmEngine::new(
        Arc::new(OpenAiCompatProvider::new(format!("{url}/v1"), "test")),
        tools.clone(),
        64,
    );
    let start = Instant::now();
    let mut peak = 0;
    let run = engine.run_batch(specs(500));
    tokio::pin!(run);
    let reports = timeout(Duration::from_secs(30), async {
        loop {
            tokio::select! {
                reports=&mut run=>break reports,
                _=sleep(Duration::from_millis(1))=>{
                    let s=engine.snapshot();
                    assert_eq!(s.total,500);
                    assert_eq!(s.queued+s.thinking+s.executing_tool+s.completed+s.failed,500);
                    assert!(s.in_flight_llm<=64);
                    peak=peak.max(s.in_flight_llm);
                }
            }
        }
    })
    .await
    .unwrap();
    let elapsed = start.elapsed().as_millis();
    assert_eq!(reports.len(), 500);
    for (index, r) in reports.iter().enumerate() {
        assert_eq!(r.state, AgentState::Completed, "{r:?}");
        assert_eq!(r.id, index.to_string());
        assert_eq!((r.turns, r.tool_calls), (2, 2));
        assert_eq!(r.final_output.as_deref(), Some("Fixed main.rs"));
    }
    let s = engine.snapshot();
    assert_eq!((s.completed, s.failed, s.in_flight_llm), (500, 0, 0));
    assert_eq!((s.total_turns, s.total_tool_calls), (1000, 1000));
    assert_eq!(
        (s.total_prompt_tokens, s.total_completion_tokens),
        (10000, 3000)
    );
    assert_eq!(tools.calls.load(SeqCst), 1000);
    assert_eq!(t.requests.load(SeqCst), 1000);
    assert!((2..=64).contains(&t.peak.load(SeqCst)));
    assert!(t.connections.load(SeqCst) < 1000);
    println!("500/500 Completed, 1000 tool calls, 1000 HTTP requests, peak in_flight_llm={peak}, server peak={}, connections={}, elapsed={elapsed} ms",t.peak.load(SeqCst),t.connections.load(SeqCst));
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        if let Some(line) = status.lines().find(|l| l.starts_with("VmHWM:")) {
            println!("{line}");
        }
    }
}

#[tokio::test]
async fn anthropic_round_trip() {
    let (url,t)=server(|headers,b|{
        assert!(headers.starts_with("post /v1/messages "));
        assert!(headers.contains("x-api-key: test"));
        assert!(headers.contains("anthropic-version: 2023-06-01"));
        assert_eq!(b["system"],"Code");
        assert_eq!(b["tools"][0]["input_schema"]["type"],"object");
        let messages=b["messages"].as_array().unwrap();
        let call=json!({"type":"tool_use","id":"one","name":"search","input":{"file":"main.rs"}});
        let content=if messages.len()==1{json!([call])}else{
            assert_eq!(messages[1],json!({"role":"assistant","content":[call]}));
            assert_eq!(messages[2],json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"one","content":json!({"agent":"0","done":"search"}).to_string()}]}));
            json!([{"type":"text","text":"Found it"}])
        };
        json!({"content":content,"usage":{"input_tokens":7,"output_tokens":3}})
    }).await;
    let engine = SwarmEngine::new(
        Arc::new(AnthropicProvider::new(url, "test")),
        Arc::new(Tools::default()),
        1,
    );
    let r = engine.run_batch(specs(1)).await.remove(0);
    assert_eq!(r.final_output.as_deref(), Some("Found it"));
    assert_eq!(
        (r.prompt_tokens, r.completion_tokens, r.tool_calls),
        (14, 6, 1)
    );
    assert_eq!(t.requests.load(SeqCst), 2);
}

#[tokio::test]
async fn cancel_and_reuse() {
    let (url, _) = server(openai).await;
    let engine = SwarmEngine::new(
        Arc::new(OpenAiCompatProvider::new(url, "test")),
        Arc::new(Tools::default()),
        1,
    );
    let (reports, _) = tokio::join!(engine.run_batch(specs(10)), async {
        while engine.snapshot().in_flight_llm == 0 {
            tokio::task::yield_now().await
        }
        engine.cancel();
    });
    assert!(reports
        .iter()
        .all(|r| r.error.as_deref() == Some("cancelled")));
    assert_eq!(engine.snapshot().failed, 10);
    let mut next = specs(1);
    next[0].max_turns = 1;
    assert_eq!(
        engine.run_batch(next).await[0].error.as_deref(),
        Some("maximum turns reached")
    );
    assert_eq!(engine.snapshot().failed, 1);
}

#[test]
fn cache_directories() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("cache-test-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let vars = shared_cache_env(&root).unwrap();
    for (key, dir) in [
        ("SCCACHE_DIR", "sccache"),
        ("CARGO_HOME", "cargo"),
        ("PNPM_STORE_DIR", "pnpm"),
        ("UV_CACHE_DIR", "uv"),
        ("PIP_CACHE_DIR", "pip"),
        ("npm_config_cache", "npm"),
    ] {
        assert_eq!(vars[key], root.join(dir).to_str().unwrap());
        assert!(root.join(dir).is_dir());
    }
    assert_eq!(vars, shared_cache_env(&root).unwrap());
    std::fs::remove_dir_all(root).unwrap();
}

use serde_json::{json, Value};
use source_harness::session::{orchestrate, Commands, EventSink, OrchestratePlan, WorkerTask};
use source_harness::transport::GatewayConfig;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct SharedBuf(Arc<Mutex<Vec<u8>>>);
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read_request(stream: &mut TcpStream) -> Value {
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    for line in reader.by_ref().lines() {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn send_sse(mut stream: TcpStream, items: Vec<Value>) {
    let event = json!({
        "type": "response.completed",
        "response": {
            "output": items,
            "usage": {"input_tokens": 512, "cached_input_tokens": 256, "output_tokens": 32, "total_tokens": 544}
        }
    });
    let sse = format!("event: response.completed\ndata: {event}\n\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    )
    .unwrap();
}

/// Routes concurrent worker requests by the worker prompt embedded in `input[0].content`.
/// Turn 1 (len == 1) emits a `write` tool call; Turn 2 (len > 1) emits `"done"`.
fn spawn_mock_gateway(
    expected_requests: usize,
    routes: Vec<(String, String, String)>, // (prompt_needle, file_path, content)
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        for idx in 0..expected_requests {
            let deadline = Instant::now() + Duration::from_secs(15);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(pair) => break pair,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() > deadline {
                            return;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept failed: {e}"),
                }
            };
            // Windows inherits the listener's non-blocking mode on accepted
            // sockets; flip back so the request reader can block on headers.
            stream.set_nonblocking(false).unwrap();
            let body = read_request(&mut stream);
            let input = body["input"].as_array().unwrap();
            let first = input[0]["content"].as_str().unwrap_or("");
            if input.len() == 1 {
                let (_, path, content) = routes
                    .iter()
                    .find(|(needle, _, _)| first.contains(needle))
                    .expect("matching route");
                let args = json!({"path": path, "content": content}).to_string();
                send_sse(
                    stream,
                    vec![json!({
                        "type": "function_call",
                        "call_id": format!("call_{idx}"),
                        "name": "write",
                        "arguments": args
                    })],
                );
            } else {
                send_sse(
                    stream,
                    vec![json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "done"}]
                    })],
                );
            }
        }
    });
    (url, handle)
}

fn gateway_cfg(url: String) -> GatewayConfig {
    GatewayConfig {
        base_url: url,
        api_key: "test".to_owned(),
        model: "mock".to_owned(),
        reasoning_effort: None,
        max_turns: 6,
        timeout_secs: 15,
        context_window: 0,
        handoff_soft_pct: 65,
        handoff_hard_pct: 82,
        max_handoffs_per_run: 12,
        rot_gc_pct: 40,
        vision: true,
    }
}

#[test]
fn orchestrate_merges_three_disjoint_workers_and_emits_jsonl_events() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("README.md"), "# base\n").unwrap();

    let (url, server) = spawn_mock_gateway(
        6,
        vec![
            ("TASK_A".to_owned(), "a.txt".to_owned(), "alpha\n".to_owned()),
            ("TASK_B".to_owned(), "b.txt".to_owned(), "beta\n".to_owned()),
            ("TASK_C".to_owned(), "c.txt".to_owned(), "gamma\n".to_owned()),
        ],
    );

    let plan = OrchestratePlan {
        workers: vec![
            WorkerTask { name: "w1".to_owned(), prompt: "TASK_A".to_owned() },
            WorkerTask { name: "w2".to_owned(), prompt: "TASK_B".to_owned() },
            WorkerTask { name: "w3".to_owned(), prompt: "TASK_C".to_owned() },
        ],
        max_parallel: 3,
        max_repair_rounds: 1,
        max_stale_retries: 2,
        cleanup_merged: true,
    };

    let raw_events = Arc::new(Mutex::new(Vec::new()));
    let sink = EventSink::writer(SharedBuf(raw_events.clone()));
    let report = orchestrate(
        root.path(),
        &plan,
        &Commands::default(),
        None,
        &gateway_cfg(url),
        Some(sink),
    )
    .unwrap();
    server.join().unwrap();

    assert_eq!(report.status, "ok");
    assert_eq!(report.merge_order.len(), 3);
    assert!(report.workers.iter().all(|w| w.status == "merged" && w.worker_dir.is_none()));
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "alpha\n");
    assert_eq!(fs::read_to_string(root.path().join("b.txt")).unwrap(), "beta\n");
    assert_eq!(fs::read_to_string(root.path().join("c.txt")).unwrap(), "gamma\n");

    let text = String::from_utf8(raw_events.lock().unwrap().clone()).unwrap();
    let parsed: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(!parsed.is_empty());
    assert!(parsed.iter().all(|v| v["schema"] == "sh.event.v1"));
    assert_eq!(parsed.iter().filter(|v| v["event"] == "worker_merge" && v["status"] == "ok").count(), 3);
}

#[test]
fn orchestrate_isolates_same_line_conflict_and_preserves_worker_dir() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("cfg.txt"), "port=8000\n").unwrap();

    let (url, server) = spawn_mock_gateway(
        4,
        vec![
            ("TASK_1".to_owned(), "cfg.txt".to_owned(), "port=8001\n".to_owned()),
            ("TASK_2".to_owned(), "cfg.txt".to_owned(), "port=8002\n".to_owned()),
        ],
    );

    let plan = OrchestratePlan {
        workers: vec![
            WorkerTask { name: "w1".to_owned(), prompt: "TASK_1".to_owned() },
            WorkerTask { name: "w2".to_owned(), prompt: "TASK_2".to_owned() },
        ],
        max_parallel: 2,
        max_repair_rounds: 1,
        max_stale_retries: 2,
        cleanup_merged: true,
    };

    let report = orchestrate(
        root.path(),
        &plan,
        &Commands::default(),
        None,
        &gateway_cfg(url),
        None,
    )
    .unwrap();
    server.join().unwrap();

    assert_eq!(report.status, "partial");
    assert_eq!(report.merge_order.len(), 1);
    let merged = report.workers.iter().filter(|w| w.status == "merged").count();
    let conflicted: Vec<_> = report.workers.iter().filter(|w| w.status == "conflict").collect();
    assert_eq!(merged, 1);
    assert_eq!(conflicted.len(), 1);
    assert!(conflicted[0].worker_dir.as_ref().is_some_and(|d| d.exists()));
    let final_cfg = fs::read_to_string(root.path().join("cfg.txt")).unwrap();
    assert!(final_cfg == "port=8001\n" || final_cfg == "port=8002\n");
}

#[test]
fn orchestrate_same_batch_workers_share_initial_base_even_when_serialized() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("cfg.txt"), "port=8000\n").unwrap();

    let (url, server) = spawn_mock_gateway(
        4,
        vec![
            ("TASK_1".to_owned(), "cfg.txt".to_owned(), "port=8001\n".to_owned()),
            ("TASK_2".to_owned(), "cfg.txt".to_owned(), "port=8002\n".to_owned()),
        ],
    );

    // max_parallel = 1 forces w1 to finish and merge completely before w2 even runs.
    // Both workers must still share the batch's initial base_revision (port=8000)
    // so w2 deterministically reports a conflict instead of silently overwriting w1.
    let plan = OrchestratePlan {
        workers: vec![
            WorkerTask { name: "w1".to_owned(), prompt: "TASK_1".to_owned() },
            WorkerTask { name: "w2".to_owned(), prompt: "TASK_2".to_owned() },
        ],
        max_parallel: 1,
        max_repair_rounds: 1,
        max_stale_retries: 2,
        cleanup_merged: true,
    };

    let report = orchestrate(
        root.path(),
        &plan,
        &Commands::default(),
        None,
        &gateway_cfg(url),
        None,
    )
    .unwrap();
    server.join().unwrap();

    assert_eq!(report.status, "partial");
    assert_eq!(report.merge_order, vec!["w1".to_owned()]);
    assert_eq!(report.workers[0].status, "merged");
    assert_eq!(report.workers[1].status, "conflict");
    assert_eq!(fs::read_to_string(root.path().join("cfg.txt")).unwrap(), "port=8001\n");
}

//! End-to-end ACP v1 smoke test: spawn `source_harness acp`, drive it over
//! stdio with a local mock Responses gateway, and assert the frames MyBuddy
//! consumes (streamed chunks, tool calls, cancellation, clean shutdown).

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn read_request(stream: &mut TcpStream) -> Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0usize;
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
    serde_json::from_slice(&body).unwrap_or(Value::Null)
}

fn respond(mut stream: TcpStream, output: Vec<Value>) {
    let event = json!({
        "type": "response.completed",
        "response": {
            "output": output,
            "usage": {
                "input_tokens": 12,
                "cached_input_tokens": 0,
                "output_tokens": 3,
                "reasoning_tokens": 0,
                "total_tokens": 15
            }
        }
    });
    let body = format!("event: response.completed\ndata: {event}\n\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .unwrap();
}

/// Serves the scripted model outputs in order, on a loopback socket owned by
/// the test process (shipping code never listens on TCP).
fn start_gateway(outputs: Vec<Vec<Value>>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    std::thread::spawn(move || {
        let mut queue: std::collections::VecDeque<Vec<Value>> = outputs.into();
        loop {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let body = read_request(&mut stream);
            if let Ok(mut requests) = captured.lock() {
                requests.push(body);
            }
            let output = queue
                .pop_front()
                .unwrap_or_else(|| vec![answer("unexpected extra gateway request")]);
            respond(stream, output);
        }
    });
    (format!("http://{address}/v1"), requests)
}

fn answer(text: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}

fn function_call(name: &str, arguments: Value) -> Value {
    json!({
        "type": "function_call",
        "call_id": "call-1",
        "name": name,
        "arguments": arguments.to_string()
    })
}

fn long_command() -> &'static str {
    if cfg!(windows) {
        "ping -n 30 127.0.0.1"
    } else {
        "sleep 30"
    }
}

struct AgentProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    stderr: Arc<Mutex<Vec<String>>>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

impl AgentProcess {
    fn spawn(gateway: &str, home: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_source_harness"))
            .arg("acp")
            .env("SOURCE_HARNESS_HOME", home)
            .env("OPENAI_BASE_URL", gateway)
            .env("OPENAI_MODEL", "fixture")
            .env_remove("SOURCE_HARNESS_MODEL_PROFILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let stderr_sink = stderr.clone();
        let stderr_pipe = child.stderr.take().unwrap();
        let stderr_reader = std::thread::spawn(move || {
            for line in BufReader::new(stderr_pipe).lines() {
                let Ok(line) = line else { break };
                stderr_sink.lock().unwrap().push(line);
            }
        });
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            stderr,
            stderr_reader: Some(stderr_reader),
        }
    }

    fn send(&mut self, frame: Value) {
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        writeln!(stdin, "{frame}").unwrap();
        stdin.flush().unwrap();
    }

    fn read_frame(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(30))
            .expect("timed out waiting for an ACP frame");
        let frame: Value = serde_json::from_str(&line).expect("stdout must be one JSON frame per line");
        assert_eq!(frame["jsonrpc"], "2.0", "frame missing jsonrpc: {frame}");
        frame
    }

    fn read_until_response(&mut self, id: i64, updates: &mut Vec<Value>) -> Value {
        loop {
            let frame = self.read_frame();
            if frame.get("method").and_then(Value::as_str) == Some("session/update") {
                updates.push(frame);
                continue;
            }
            assert_eq!(frame["id"], id, "unexpected response while waiting for {id}: {frame}");
            return frame;
        }
    }

    fn wait_for_tool_call(&mut self, updates: &mut Vec<Value>) {
        loop {
            let frame = self.read_frame();
            if frame.get("method").and_then(Value::as_str) != Some("session/update") {
                panic!("unexpected response before tool_call: {frame}");
            }
            let is_exec_start = frame["params"]["update"]["sessionUpdate"] == "tool_call"
                && frame["params"]["update"]["name"] == "exec";
            updates.push(frame);
            if is_exec_start {
                return;
            }
        }
    }

    fn shutdown(mut self) -> String {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.try_wait().unwrap() {
                Some(status) => {
                    assert!(status.success(), "acp exited with {status}");
                    break;
                }
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    panic!("acp did not exit after stdin closed");
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        self.stderr.lock().unwrap().join("\n")
    }
}

#[test]
fn acp_stdio_round_trip_and_cancel() {
    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (gateway, _requests) = start_gateway(vec![
        vec![answer("hello from acp")],
        vec![function_call("exec", json!({"command": long_command()}))],
        vec![answer("after cancel")],
    ]);
    let mut agent = AgentProcess::spawn(&gateway, home.path());

    agent.send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "acp-stdio-test", "version": "0"}
        }
    }));
    let initialized = agent.read_until_response(1, &mut Vec::new());
    assert_eq!(initialized["result"]["protocolVersion"], 1);
    assert_eq!(initialized["result"]["agentCapabilities"]["loadSession"], false);

    agent.send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {"cwd": workspace.path().to_string_lossy(), "mcpServers": []}
    }));
    let created = agent.read_until_response(2, &mut Vec::new());
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("session/new must return a sessionId")
        .to_owned();

    let mut updates = Vec::new();
    agent.send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/prompt",
        "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "hello"}]}
    }));
    let first = agent.read_until_response(3, &mut updates);
    assert_eq!(first["result"]["stopReason"], "end_turn", "{first}");
    assert!(
        updates.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "agent_message_chunk"
                && update["content"]["text"].as_str().is_some_and(|text| text.contains("hello from acp"))
        }),
        "no streamed agent_message_chunk in {updates:?}"
    );
    assert!(
        updates.iter().any(|frame| frame["params"]["update"]["sessionUpdate"] == "usage_update"),
        "no usage_update in {updates:?}"
    );

    let mut cancel_updates = Vec::new();
    agent.send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/prompt",
        "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "run the long command"}]}
    }));
    agent.wait_for_tool_call(&mut cancel_updates);
    agent.send(json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": session_id}
    }));
    let cancelled = agent.read_until_response(4, &mut cancel_updates);
    assert_eq!(cancelled["result"]["stopReason"], "cancelled", "{cancelled}");

    // A cancelled turn must not poison the next prompt in the same process.
    let mut after_cancel = Vec::new();
    agent.send(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "session/prompt",
        "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "continue after cancel"}]}
    }));
    let resumed = agent.read_until_response(5, &mut after_cancel);
    assert_eq!(resumed["result"]["stopReason"], "end_turn", "{resumed}");
    assert!(
        after_cancel.iter().any(|frame| {
            let update = &frame["params"]["update"];
            update["sessionUpdate"] == "agent_message_chunk"
                && update["content"]["text"].as_str().is_some_and(|text| text.contains("after cancel"))
        }),
        "the turn after a cancel must run and stream normally: {after_cancel:?}"
    );

    agent.send(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "session/close",
        "params": {"sessionId": session_id}
    }));
    let closed = agent.read_until_response(6, &mut Vec::new());
    assert!(closed.get("result").is_some(), "{closed}");

    agent.shutdown();
}

#[test]
fn resume_keeps_prior_context_in_a_new_process() {
    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (gateway, requests) = start_gateway(vec![
        vec![answer("noted")],
        vec![answer("zebra")],
    ]);
    let cwd = workspace.path().to_str().unwrap();

    let mut first = AgentProcess::spawn(&gateway, home.path());
    first.send(json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}
    }));
    let initialized = first.read_until_response(1, &mut Vec::new());
    assert_eq!(initialized["result"]["agentCapabilities"]["sessionCapabilities"]["resume"], json!({}));

    first.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": cwd, "mcpServers": []}
    }));
    let created = first.read_until_response(2, &mut Vec::new());
    let session_id = created["result"]["sessionId"].as_str().unwrap().to_owned();

    first.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session_id.as_str(), "prompt": [{"type": "text", "text": "remember the code word: zebra"}]}
    }));
    let first_response = first.read_until_response(3, &mut Vec::new());
    assert_eq!(first_response["result"]["stopReason"], "end_turn", "{first_response}");

    first.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/close",
        "params": {"sessionId": session_id.as_str()}
    }));
    first.read_until_response(4, &mut Vec::new());
    first.shutdown();

    let mut second = AgentProcess::spawn(&gateway, home.path());
    second.send(json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}
    }));
    second.read_until_response(1, &mut Vec::new());
    second.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/resume",
        "params": {"sessionId": session_id.as_str(), "cwd": cwd, "mcpServers": []}
    }));
    let resumed = second.read_until_response(2, &mut Vec::new());
    assert!(resumed.get("result").is_some(), "{resumed}");

    second.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session_id.as_str(), "prompt": [{"type": "text", "text": "what is the code word?"}]}
    }));
    let second_response = second.read_until_response(3, &mut Vec::new());
    assert_eq!(second_response["result"]["stopReason"], "end_turn", "{second_response}");
    second.shutdown();

    let bodies = requests.lock().unwrap();
    assert!(
        bodies.iter().any(|body| body.to_string().contains("remember the code word: zebra")),
        "the resumed turn must replay the earlier user message into the model input"
    );
}

#[test]
fn snapshots_disabled_persists_into_a_new_acp_process() {
    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    for index in 0..5 {
        std::fs::write(workspace.path().join(format!("file-{index}.txt")), "seed").unwrap();
    }
    std::fs::create_dir_all(workspace.path().join(".sourceharness")).unwrap();
    std::fs::write(
        workspace.path().join(".sourceharness/config.json"),
        r#"{"max_list_entries":3}"#,
    ).unwrap();
    let (gateway, _requests) = start_gateway(vec![
        vec![answer("first turn")],
        vec![answer("second turn")],
    ]);
    let cwd = workspace.path().to_str().unwrap();

    let mut first = AgentProcess::spawn(&gateway, home.path());
    first.send(json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}
    }));
    first.read_until_response(1, &mut Vec::new());
    first.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": cwd, "mcpServers": []}
    }));
    let created = first.read_until_response(2, &mut Vec::new());
    let session_id = created["result"]["sessionId"].as_str().unwrap().to_owned();
    first.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session_id.as_str(), "prompt": [{"type": "text", "text": "first"}]}
    }));
    let first_turn = first.read_until_response(3, &mut Vec::new());
    assert_eq!(first_turn["result"]["stopReason"], "end_turn", "{first_turn}");
    first.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/close",
        "params": {"sessionId": session_id.as_str()}
    }));
    first.read_until_response(4, &mut Vec::new());
    let first_stderr = first.shutdown();
    assert!(
        first_stderr.contains("workspace snapshots disabled"),
        "the first turn must report the one-time degradation: {first_stderr}"
    );

    let mut second = AgentProcess::spawn(&gateway, home.path());
    second.send(json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}
    }));
    second.read_until_response(1, &mut Vec::new());
    second.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/resume",
        "params": {"sessionId": session_id.as_str(), "cwd": cwd, "mcpServers": []}
    }));
    let resumed = second.read_until_response(2, &mut Vec::new());
    assert!(resumed.get("result").is_some(), "{resumed}");
    second.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session_id.as_str(), "prompt": [{"type": "text", "text": "second"}]}
    }));
    let second_turn = second.read_until_response(3, &mut Vec::new());
    assert_eq!(second_turn["result"]["stopReason"], "end_turn", "{second_turn}");
    second.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/close",
        "params": {"sessionId": session_id.as_str()}
    }));
    second.read_until_response(4, &mut Vec::new());
    let second_stderr = second.shutdown();
    assert!(
        !second_stderr.contains("workspace snapshots disabled"),
        "a resumed process must reuse the disabled state instead of rescanning: {second_stderr}"
    );
}

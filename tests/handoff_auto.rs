use serde_json::{json, Value};
use source_harness::session::{Commands, Options, Session};
use source_harness::transport::{GatewayConfig, ResponsesClient};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SESSION: &str = "work";

struct Reply {
    input_tokens: u64,
    items: Vec<Value>,
}

impl Reply {
    fn new(input_tokens: u64, items: Vec<Value>) -> Self {
        Self { input_tokens, items }
    }
}

fn read_call(id: &str) -> Value {
    json!({"type":"function_call","call_id":id,"name":"read","arguments":"{\"path\":\"a.txt\"}"})
}

fn validate_call(id: &str) -> Value {
    json!({"type":"function_call","call_id":id,"name":"validate","arguments":"{\"check\":\"unit\"}"})
}

fn text(text: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}

fn request(stream: &mut TcpStream) -> Value {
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

fn respond(mut stream: TcpStream, reply: Reply) {
    let event = json!({
        "type":"response.completed",
        "response":{"output":reply.items,"usage":{"input_tokens":reply.input_tokens,"total_tokens":reply.input_tokens}}
    });
    let sse = format!("event: response.completed\ndata: {event}\n\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    ).unwrap();
}

/// Serves the scripted replies in order and records every request body the session sends.
fn gateway(replies: Vec<Reply>) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let handle = thread::spawn(move || {
        for reply in replies {
            let deadline = Instant::now() + Duration::from_secs(15);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(pair) => break pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() > deadline {
                            return;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("mock gateway accept failed: {error}"),
                }
            };
            // Windows inherits the listener's non-blocking mode on accepted
            // sockets; flip back so the request reader can block on headers.
            stream.set_nonblocking(false).unwrap();
            let body = request(&mut stream);
            recorded.lock().unwrap().push(body);
            respond(stream, reply);
        }
    });
    (url, requests, handle)
}

fn workspace(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("sh-handoff-auto-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("ws")).unwrap();
    fs::write(base.join("ws/a.txt"), "hello\n").unwrap();
    base
}

/// A deterministic external check: the harness binary's own help path exits 0 without touching the workspace.
fn commands(base: &Path) -> Commands {
    let file = base.join("checks.json");
    let program = env!("CARGO_BIN_EXE_source_harness");
    fs::write(&file, serde_json::to_vec(&json!({"unit":{"program":program,"args":["help"]}})).unwrap()).unwrap();
    Commands::from_compact_file(&file, &base.join("ws")).unwrap()
}

fn client(url: &str, context_window: usize) -> ResponsesClient {
    ResponsesClient::new(GatewayConfig {
        base_url: url.to_owned(),
        api_key: "fixture".to_owned(),
        model: "fixture".to_owned(),
        reasoning_effort: None,
        max_turns: 20,
        timeout_secs: 10,
        context_window,
        handoff_soft_pct: 65,
        handoff_hard_pct: 82,
        max_handoffs_per_run: 12,
        rot_gc_pct: 40,
    })
}

fn session(base: &Path) -> Session {
    Session::open(&base.join("ws"), SESSION, Options { commands: commands(base) }).unwrap()
}

fn events(base: &Path) -> Vec<Value> {
    let path = base.join("ws/.sourceharness/sessions").join(SESSION).join("events.jsonl");
    fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn handoff(base: &Path) -> Value {
    events(base).into_iter().find(|event| event["kind"] == "handoff").expect("a handoff event")
}

fn blob(base: &Path, hash: &str) -> Value {
    let path = base.join("ws/.sourceharness/sessions").join(SESSION).join("blobs").join(hash);
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn seed(base: &Path) -> String {
    let event = handoff(base);
    let input = blob(base, event["data"]["seed_input"].as_str().unwrap());
    input[0]["content"].as_str().unwrap().to_owned()
}

fn finish(base: PathBuf, session: Session) {
    drop(session);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn soft_handoff_triggers_at_green_validate_and_reuses_new_prefix() {
    let (url, requests, server) = gateway(vec![
        Reply::new(100, vec![read_call("c1")]),
        Reply::new(2800, vec![read_call("c2")]),
        Reply::new(2800, vec![validate_call("c3")]),
        Reply::new(50, vec![text(
            "```json\n{\"completed\":[\"read the file\"],\"in_progress\":\"Working on the parser.\",\"remaining\":[\"validate\"],\"decisions\":[\"keep streaming\"],\"dead_ends\":[\"regex rewrite\"],\"next_reads\":[\"a.txt\"]}\n```",
        )]),
        Reply::new(100, vec![read_call("c4")]),
        Reply::new(100, vec![read_call("c5")]),
        Reply::new(100, vec![text("done")]),
    ]);
    let base = workspace("soft");
    let mut session = session(&base);
    let output = session.run(&client(&url, 4000), Some("Do the task.")).unwrap();
    server.join().unwrap();

    assert_eq!(output, "done");
    let event = handoff(&base);
    assert_eq!(event["data"]["trigger"], "soft_milestone");
    assert_eq!(event["data"]["degraded"], false);
    assert_eq!(event["data"]["epoch"], 1);
    assert_eq!(event["data"]["note_usage"]["input_tokens"], 50);
    let packet = blob(&base, event["data"]["packet"].as_str().unwrap());
    assert_eq!(packet["semantics"]["in_progress"], "Working on the parser.");
    assert_eq!(packet["semantics"]["completed"][0], "read the file");
    assert_eq!(packet["semantics"]["decisions"][0], "keep streaming");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 7, "three plain rounds, validate, note turn, then three new-epoch rounds");
    assert_eq!(requests[3]["tools"], requests[0]["tools"], "the note turn must reuse the main loop's tool prefix");
    let seed = seed(&base);
    assert_eq!(requests[4]["input"].as_array().unwrap().len(), 1, "the new epoch starts from the seed alone");
    assert_eq!(requests[4]["input"][0]["content"], seed);
    assert_eq!(requests[5]["input"][0]["content"], seed);
    assert_eq!(requests[6]["input"][0]["content"], seed);
    assert!(requests[5]["input"].as_array().unwrap().len() > 1);
    drop(requests);
    finish(base, session);
}

#[test]
fn hard_handoff_triggers_without_green_check() {
    let (url, requests, server) = gateway(vec![
        Reply::new(900, vec![read_call("c1")]),
        Reply::new(50, vec![text(
            "{\"completed\":[],\"in_progress\":\"Still hardening.\",\"remaining\":[\"finish\"],\"decisions\":[],\"dead_ends\":[],\"next_reads\":[]}",
        )]),
        Reply::new(100, vec![text("done")]),
    ]);
    let base = workspace("hard");
    let mut session = session(&base);
    let output = session.run(&client(&url, 1000), Some("Do the task.")).unwrap();
    server.join().unwrap();

    assert_eq!(output, "done");
    let event = handoff(&base);
    assert_eq!(event["data"]["trigger"], "hard_budget");
    assert_eq!(event["data"]["degraded"], false);
    let packet = blob(&base, event["data"]["packet"].as_str().unwrap());
    assert_eq!(packet["semantics"]["in_progress"], "Still hardening.");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1]["tools"], requests[0]["tools"]);
    assert_eq!(requests[2]["input"][0]["content"], seed(&base));
    drop(requests);
    finish(base, session);
}

#[test]
fn bad_handoff_json_degrades_gracefully_to_kernel_facts() {
    let (url, requests, server) = gateway(vec![
        Reply::new(900, vec![read_call("c1")]),
        Reply::new(50, vec![text("I could not produce JSON, sorry.")]),
        Reply::new(100, vec![text("done")]),
    ]);
    let base = workspace("degraded");
    let mut session = session(&base);
    let output = session.run(&client(&url, 1000), Some("Do the task.")).unwrap();
    server.join().unwrap();

    assert_eq!(output, "done");
    let event = handoff(&base);
    assert_eq!(event["data"]["trigger"], "hard_budget");
    assert_eq!(event["data"]["degraded"], true);
    let packet = blob(&base, event["data"]["packet"].as_str().unwrap());
    assert!(packet["semantics"].is_null());
    let seed = seed(&base);
    assert!(seed.contains("# Original Task"));
    assert!(seed.contains("Do the task."));
    assert!(!seed.contains("sorry"));

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2]["input"][0]["content"], seed);
    drop(requests);
    finish(base, session);
}

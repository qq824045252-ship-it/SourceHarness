use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::thread;
use std::time::Duration;

fn read_request(stream: &mut TcpStream) -> Value {
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut reader = BufReader::new(stream);
    let mut length = None;
    for line in reader.by_ref().lines() {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn send_response(mut stream: TcpStream, items: Vec<Value>) {
    let event = json!({"type":"response.completed","response":{"output":items,"usage":{"total_tokens":32}}});
    let sse = format!("event: response.completed\ndata: {event}\n\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    )
    .unwrap();
}

#[test]
fn auto_loads_global_config_skills_and_mcp_over_real_cli() {
    let python = ["python", "python3"]
        .into_iter()
        .find(|bin| Command::new(bin).arg("--version").output().is_ok());
    let Some(python) = python else {
        return;
    };

    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();

    // 1. Initialize global config folder via `source_harness init` using SOURCE_HARNESS_HOME.
    let init_out = Command::new(env!("CARGO_BIN_EXE_source_harness"))
        .arg("init")
        .env("SOURCE_HARNESS_HOME", home.path())
        .output()
        .unwrap();
    assert!(init_out.status.success(), "{}", String::from_utf8_lossy(&init_out.stderr));
    assert!(home.path().join("config.json").is_file());
    assert!(home.path().join("model.json").is_file());
    assert!(home.path().join("mcp.json").is_file());
    assert!(home.path().join("skills").is_dir());

    // 2. Seed a global skill in `<home>/skills/deploy-check/SKILL.md`.
    let skill_dir = home.path().join("skills/deploy-check");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: deploy-check\ndescription: Verify release checklist before shipping.\n---\n# Deploy Check\nMAGIC_SKILL_RULE=42\n",
    )
    .unwrap();

    // 3. Seed a global stdio MCP server in `<home>/mcp.json`.
    let mcp_script = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock", "version": "1.0"}}}
    elif method == "tools/list":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "ping", "description": "Return pong", "inputSchema": {"type": "object", "properties": {"who": {"type": "string"}}}}]}}
    elif method == "tools/call":
        who = msg["params"]["arguments"].get("who", "world")
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "pong:" + who}], "isError": False}}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    fs::write(
        home.path().join("mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "local": {
                    "command": python,
                    "args": ["-u", "-c", mcp_script],
                    "timeout_secs": 10
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 4. Start a mock Responses API gateway that verifies auto-loaded skill catalog + tools,
    //    then loads the skill via `read(path=...)` and calls `mcp__local__ping`.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let gateway = format!("http://{addr}/v1");

    fs::write(
        home.path().join("model.json"),
        serde_json::to_string_pretty(&json!({
            "default": "mock",
            "models": {
                "mock": {
                    "base_url": gateway,
                    "api_key": "test-key",
                    "model": "mock-from-home",
                    "reasoning_effort": "none",
                    "context_window": 128000
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let skill_path = skill_dir.join("SKILL.md").to_string_lossy().into_owned();
    let server = thread::spawn(move || {
        // Turn 1: assert instructions include deploy-check with its SKILL.md path,
        // no separate `skill` tool is registered, and `read` + `mcp__local__ping` are present.
        let (mut s1, _) = listener.accept().unwrap();
        let req1 = read_request(&mut s1);
        assert_eq!(req1["model"], "mock-from-home");
        let instructions = req1["instructions"].as_str().unwrap_or("");
        assert!(
            instructions.contains("deploy-check")
                && instructions.contains("Verify release checklist")
                && instructions.contains("SKILL.md"),
            "instructions missing auto-loaded skill: {instructions}"
        );
        let tool_names: Vec<&str> = req1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(!tool_names.contains(&"skill"), "unexpected skill tool: {tool_names:?}");
        assert!(tool_names.contains(&"read"), "tools: {tool_names:?}");
        assert!(tool_names.contains(&"mcp__local__ping"), "tools: {tool_names:?}");
        send_response(
            s1,
            vec![
                json!({"type":"function_call","call_id":"c1","name":"read","arguments":json!({"path":skill_path}).to_string()}),
                json!({"type":"function_call","call_id":"c2","name":"mcp__local__ping","arguments":json!({"who":"harness"}).to_string()}),
            ],
        );

        // Turn 2: assert both tool outputs reached the model.
        let (mut s2, _) = listener.accept().unwrap();
        let req2 = read_request(&mut s2);
        let serialized = req2["input"].to_string();
        assert!(serialized.contains("MAGIC_SKILL_RULE=42"), "missing skill output: {serialized}");
        assert!(serialized.contains("pong:harness"), "missing mcp output: {serialized}");
        send_response(
            s2,
            vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"verified"}]})],
        );
    });

    let out = Command::new(env!("CARGO_BIN_EXE_source_harness"))
        .args(["agent", "--root", ws.path().to_str().unwrap(), "--prompt", "check release"])
        .env("SOURCE_HARNESS_HOME", home.path())
        .env_remove("OPENAI_BASE_URL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_MODEL")
        .env_remove("OPENAI_REASONING_EFFORT")
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "verified");
}

#[test]
fn skills_check_rejects_corrupt_workspace_config() {
    let ws = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join(".sourceharness")).unwrap();
    fs::write(ws.path().join(".sourceharness/config.json"), "{ invalid json").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_source_harness"))
        .args(["skills", "check", "--root", ws.path().to_str().unwrap()])
        .env("SOURCE_HARNESS_HOME", home.path())
        .output()
        .unwrap();
    assert!(!out.status.success(), "skills check must fail on invalid config.json");
    assert_eq!(out.status.code(), Some(3), "expected runtime error exit code 3");
}

#[test]
fn agent_injects_global_and_workspace_agents_md_and_respects_isolation() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();

    fs::write(
        home.path().join("model.json"),
        serde_json::to_string(&json!({
            "base_url": format!("http://{addr}/v1"),
            "api_key": "test-key",
            "model": "mock-agents-md"
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(home.path().join("AGENTS.md"), "GLOBAL_AGENT_RULE=alpha\n").unwrap();
    fs::write(ws.path().join("AGENTS.md"), "WORKSPACE_AGENT_RULE=beta\n").unwrap();

    let server = thread::spawn(move || {
        // Request 1: both global and workspace AGENTS.md are injected in order.
        let (mut s1, _) = listener.accept().unwrap();
        let req1 = read_request(&mut s1);
        let inst1 = req1["instructions"].as_str().unwrap_or("");
        let pos_g = inst1
            .find("GLOBAL_AGENT_RULE=alpha")
            .expect("missing global AGENTS.md");
        let pos_w = inst1
            .find("WORKSPACE_AGENT_RULE=beta")
            .expect("missing workspace AGENTS.md");
        assert!(pos_g < pos_w, "workspace AGENTS.md must follow global: {inst1}");
        send_response(
            s1,
            vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok-both"}]})],
        );

        // Request 2: with agents_md_inherit_global=false, only workspace AGENTS.md is injected.
        let (mut s2, _) = listener.accept().unwrap();
        let req2 = read_request(&mut s2);
        let inst2 = req2["instructions"].as_str().unwrap_or("");
        assert!(!inst2.contains("GLOBAL_AGENT_RULE=alpha"), "global AGENTS.md leaked: {inst2}");
        assert!(inst2.contains("WORKSPACE_AGENT_RULE=beta"), "missing workspace AGENTS.md: {inst2}");
        send_response(
            s2,
            vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok-ws-only"}]})],
        );
    });

    let out1 = Command::new(env!("CARGO_BIN_EXE_source_harness"))
        .args(["agent", "--root", ws.path().to_str().unwrap(), "--session", "s-both", "--prompt", "hi"])
        .env("SOURCE_HARNESS_HOME", home.path())
        .env_remove("OPENAI_BASE_URL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_MODEL")
        .env_remove("OPENAI_REASONING_EFFORT")
        .output()
        .unwrap();
    assert!(out1.status.success(), "stderr: {}", String::from_utf8_lossy(&out1.stderr));
    assert_eq!(String::from_utf8_lossy(&out1.stdout).trim(), "ok-both");

    fs::create_dir_all(ws.path().join(".sourceharness")).unwrap();
    fs::write(
        ws.path().join(".sourceharness/config.json"),
        r#"{"agents_md_inherit_global": false}"#,
    )
    .unwrap();
    let out2 = Command::new(env!("CARGO_BIN_EXE_source_harness"))
        .args(["agent", "--root", ws.path().to_str().unwrap(), "--session", "s-ws", "--prompt", "hi"])
        .env("SOURCE_HARNESS_HOME", home.path())
        .env_remove("OPENAI_BASE_URL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_MODEL")
        .env_remove("OPENAI_REASONING_EFFORT")
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(out2.status.success(), "stderr: {}", String::from_utf8_lossy(&out2.stderr));
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "ok-ws-only");
}

#[test]
fn custom_source_harness_home_skips_agents_skills_directory() {
    let home = tempfile::tempdir().unwrap();
    let sh_home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();

    // A fake OS home with ~/.agents/skills that must be skipped when
    // SOURCE_HARNESS_HOME is explicitly set (matching AGENTS.md behavior).
    let agents_skill = home.path().join(".agents/skills/agents-only");
    fs::create_dir_all(&agents_skill).unwrap();
    fs::write(
        agents_skill.join("SKILL.md"),
        "---\nname: agents-only\ndescription: From ~/.agents/skills.\n---\nBody\n",
    )
    .unwrap();

    let sh_skill = sh_home.path().join("skills/sh-only");
    fs::create_dir_all(&sh_skill).unwrap();
    fs::write(
        sh_skill.join("SKILL.md"),
        "---\nname: sh-only\ndescription: From SOURCE_HARNESS_HOME/skills.\n---\nBody\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_source_harness"))
        .args(["skills", "check", "--root", ws.path().to_str().unwrap()])
        .env("SOURCE_HARNESS_HOME", sh_home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout: {stdout} stderr: {stderr}");
    assert!(
        stdout.contains("1 skill(s)"),
        "expected only the SOURCE_HARNESS_HOME skill (agents skills skipped): {stdout}"
    );
}

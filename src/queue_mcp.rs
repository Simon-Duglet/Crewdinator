//! `crewdinator queue-mcp`: a stdio MCP server that gives a team lead the remote work queue on the master's Crewdinator.
//! Configured by CREWDINATOR_QUEUE_URL (`http://host:port`), CREWDINATOR_QUEUE_TOKEN and CREWDINATOR_MACHINE. With
//! CREWDINATOR_QUEUE_ROLE=master (the master team's lead) it also lists, starts and messages the worker teams.
//! Hand-written JSON-RPC (one message per line) and a plain HTTP/1.1 client: no async runtime, works on Windows.
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// The master's queue, as the tools see it. A trait so tests can stand in for the HTTP server.
pub trait Queue {
    /// Sends `body` (None for GET) to `path` and returns the JSON reply.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String>;
}

/// The master's queue over HTTP.
pub struct Http {
    pub url: String,
    pub token: String,
}

impl Queue for Http {
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let (status, reply) = http(&self.url, &self.token, method, path, body)?;
        if !(200..300).contains(&status) {
            let reply = reply.trim();
            return Err(format!("the queue answered HTTP {status}{}", if reply.is_empty() { String::new() } else { format!(": {reply}") }));
        }
        Ok(if reply.trim().is_empty() { Value::Null } else { serde_json::from_str(&reply).map_err(|e| format!("bad reply from the queue: {e}"))? })
    }
}

/// Runs the server on stdin/stdout until stdin closes.
pub fn run() -> i32 {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let queue = Http { url: env("CREWDINATOR_QUEUE_URL"), token: env("CREWDINATOR_QUEUE_TOKEN") };
    let machine = env("CREWDINATOR_MACHINE");
    let master = env("CREWDINATOR_QUEUE_ROLE") == "master";
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(request) => handle(&request, &queue, &machine, master),
            Err(e) => Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } })),
        };
        if let Some(reply) = reply
            && writeln!(stdout, "{reply}").and_then(|_| stdout.flush()).is_err()
        {
            break;
        }
    }
    0
}

/// The reply to one JSON-RPC message; None for notifications. `master`: also offer the worker-team tools.
pub fn handle(request: &Value, queue: &dyn Queue, machine: &str, master: bool) -> Option<Value> {
    let id = request.get("id")?.clone();
    let method = request["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => json!({
            // Answer with the client's version: the server uses nothing version-specific.
            "protocolVersion": request["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "crewdinator-queue", "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools(master) }),
        "tools/call" => {
            let params = &request["params"];
            let (text, failed) = match call_tool(params["name"].as_str().unwrap_or(""), &params["arguments"], queue, machine, master) {
                Ok(text) => (text, false),
                Err(e) => (e, true),
            };
            json!({ "content": [{ "type": "text", "text": text }], "isError": failed })
        }
        _ => return Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {method}") } })),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tools(master: bool) -> Value {
    let mut tools = json!([
        {
            "name": "queue_task",
            "description": "Queue a piece of work for whichever team PC frees up first. The description must be self-contained: \
                the repository, the branch to start from (origin/master), what to change and the acceptance criteria, since \
                the team that picks it up has none of your context. Returns the task id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "subject": { "type": "string", "description": "One-line title." },
                    "description": { "type": "string", "description": "Everything another team needs to do the work." },
                },
                "required": ["subject", "description"],
            },
        },
        {
            "name": "complete_task",
            "description": "Mark a remote task done. The result summarizes what was done and must name the branch the work was pushed to.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The remote task id." },
                    "result": { "type": "string", "description": "Summary of the outcome, naming the pushed branch." },
                },
                "required": ["id", "result"],
            },
        },
        {
            "name": "queue_status",
            "description": "List the remote queue: every task with its status (queued, claimed, done), who claimed it and its result.",
            "inputSchema": { "type": "object", "properties": {} },
        },
    ]);
    if master {
        let team = json!({
            "type": "object",
            "properties": {
                "machine": { "type": "string", "description": "The worker's machine, as `remote_teams` lists it." },
                "team": { "type": "string", "description": "The worker's team, as `remote_teams` lists it." },
            },
            "required": ["machine", "team"],
        });
        let mut message = team.clone();
        message["properties"]["text"] = json!({ "type": "string", "description": "What to tell that team's lead." });
        message["required"] = json!(["machine", "team", "text"]);
        let extra = json!([
            {
                "name": "remote_teams",
                "description": "List the worker teams linked to this master: whether each is connected, running (started) and \
                    idle (ready for the next queued task), whether it accepts remote control, its members and what they are \
                    doing, and the queued task it holds, if any.",
                "inputSchema": { "type": "object", "properties": {} },
            },
            {
                "name": "start_remote_team",
                "description": "Start a stopped worker team. Once its lead is up and idle it claims the next queued task on its own. \
                    Needs remote control on for that worker.",
                "inputSchema": team,
            },
            {
                "name": "stop_remote_team",
                "description": "Stop a worker team. Only when the user asks for it: a task it holds goes back to the queue only after 10 minutes.",
                "inputSchema": team,
            },
            {
                "name": "message_remote_lead",
                "description": "Send a message to a running worker team's lead, e.g. to nudge it about a queued task.",
                "inputSchema": message,
            },
        ]);
        tools.as_array_mut().unwrap().extend(extra.as_array().unwrap().iter().cloned());
    }
    tools
}

/// Escapes a path segment (team and machine names may hold spaces).
fn percent_encode(segment: &str) -> String {
    segment
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

fn call_tool(name: &str, args: &Value, queue: &dyn Queue, machine: &str, master: bool) -> Result<String, String> {
    let arg = |k: &str| match &args[k] {
        Value::String(s) if !s.trim().is_empty() => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(format!("`{k}` is required")),
    };
    match name {
        "queue_task" => {
            let body = json!({ "subject": arg("subject")?, "description": arg("description")?, "origin": machine });
            let reply = queue.call("POST", "/queue", Some(&body))?;
            let id = match &reply["id"] {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => return Err(format!("the queue did not return an id: {reply}")),
            };
            Ok(format!("Queued as remote task {id}. Its result will arrive as a message starting \"[Remote task {id} completed by ...]\"."))
        }
        "complete_task" => {
            let (id, result) = (arg("id")?, arg("result")?);
            if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                return Err(format!("bad task id `{id}`"));
            }
            queue.call("POST", &format!("/queue/{id}/complete"), Some(&json!({ "machine": machine, "result": result })))?;
            Ok(format!("Remote task {id} marked done."))
        }
        "queue_status" => {
            let reply = queue.call("GET", "/queue", None)?;
            let list = reply.as_array().ok_or_else(|| format!("unexpected reply from the queue: {reply}"))?;
            Ok(if list.is_empty() { "The queue is empty.".into() } else { serde_json::to_string_pretty(list).unwrap_or_default() })
        }
        "remote_teams" if master => {
            let reply = queue.call("GET", "/remotes", None)?;
            let list = reply.as_array().ok_or_else(|| format!("unexpected reply from the master: {reply}"))?;
            Ok(if list.is_empty() { "No worker team has connected to this master.".into() } else { serde_json::to_string_pretty(list).unwrap_or_default() })
        }
        "start_remote_team" | "stop_remote_team" | "message_remote_lead" if master => {
            let (worker, team) = (arg("machine")?, arg("team")?);
            let (body, done) = match name {
                "start_remote_team" => (
                    json!({ "action": "start_team" }),
                    format!("Asked {team} on {worker} to start. Once its lead is up and idle it claims the next queued task; follow it with `remote_teams`."),
                ),
                "stop_remote_team" => (json!({ "action": "stop_team" }), format!("Asked {team} on {worker} to stop.")),
                _ => (json!({ "action": "message_lead", "text": arg("text")? }), format!("Message sent to the lead of {team} on {worker}.")),
            };
            queue.call("POST", &format!("/remotes/{}/{}/command", percent_encode(&worker), percent_encode(&team)), Some(&body))?;
            Ok(done)
        }
        _ => Err(format!("unknown tool {name}")),
    }
}

/// One HTTP/1.1 request to `base` (`http://host:port`). Returns the status and body.
fn http(base: &str, token: &str, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, String), String> {
    let rest = base.trim().strip_prefix("http://").ok_or_else(|| format!("CREWDINATOR_QUEUE_URL must start with http:// (got `{base}`)"))?;
    let host = rest.trim_end_matches('/');
    let addr = if host.rsplit_once(':').is_some_and(|(_, port)| port.parse::<u16>().is_ok()) { host.to_string() } else { format!("{host}:80") };
    let fail = |e: std::io::Error| format!("could not reach the queue at {base}: {e}");
    let mut stream = TcpStream::connect(&addr).map_err(fail)?;
    stream.set_read_timeout(Some(Duration::from_secs(30))).map_err(fail)?;
    let body = body.map(Value::to_string).unwrap_or_default();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept: application/json\r\n");
    if !token.is_empty() {
        request += &format!("Authorization: Bearer {token}\r\n");
    }
    if method != "GET" {
        request += &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len());
    }
    request += "\r\n";
    request += &body;
    stream.write_all(request.as_bytes()).map_err(fail)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(fail)?;
    parse_response(&raw)
}

/// Splits a raw HTTP/1.1 response into its status and body, undoing chunked encoding.
fn parse_response(raw: &[u8]) -> Result<(u16, String), String> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("the queue sent a truncated reply")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut body = &raw[split + 4..];
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| format!("bad HTTP status line: {head}"))?;
    let header = |name: &str| {
        head.lines().skip(1).find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()))
    };
    if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        let mut out = Vec::new();
        loop {
            let eol = body.windows(2).position(|w| w == b"\r\n").ok_or("bad chunked reply")?;
            let size = String::from_utf8_lossy(&body[..eol]);
            let size = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "bad chunk size")?;
            body = &body[eol + 2..];
            if size == 0 || body.len() < size {
                break;
            }
            out.extend_from_slice(&body[..size]);
            body = body.get(size + 2..).unwrap_or(&[]);
        }
        return Ok((status, String::from_utf8_lossy(&out).into_owned()));
    }
    if let Some(len) = header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        body = &body[..len.min(body.len())];
    }
    Ok((status, String::from_utf8_lossy(body).into_owned()))
}

/// The `claude` flags that add this server to a lead's session, next to its other servers.
/// `master`: the master team's lead, which also gets the worker-team tools.
pub fn launch_args(url: &str, token: &str, machine: &str, master: bool) -> Vec<String> {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "crewdinator".into());
    let config = json!({ "mcpServers": { "crewdinator-queue": {
        "command": exe,
        "args": ["queue-mcp"],
        "env": { "CREWDINATOR_QUEUE_URL": url, "CREWDINATOR_QUEUE_TOKEN": token, "CREWDINATOR_MACHINE": machine,
            "CREWDINATOR_QUEUE_ROLE": if master { "master" } else { "worker" } },
    } } });
    vec!["--mcp-config".into(), config.to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Records each call and answers with canned replies.
    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<(String, String, Option<Value>)>>,
        reply: Option<Result<Value, String>>,
    }

    impl Queue for Fake {
        fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
            self.calls.borrow_mut().push((method.into(), path.into(), body.cloned()));
            self.reply.clone().unwrap_or(Ok(Value::Null))
        }
    }

    fn call(queue: &Fake, name: &str, args: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": name, "arguments": args } });
        let reply = handle(&request, queue, "pc-1", true).unwrap();
        assert_eq!(reply["id"], 7);
        reply["result"].clone()
    }

    #[test]
    fn initializes_and_lists_tools() {
        let q = Fake::default();
        let init = handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } }), &q, "m", false).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        assert_eq!(handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), &q, "m", false), None);
        let list = handle(&json!({ "jsonrpc": "2.0", "id": "a", "method": "tools/list" }), &q, "m", false).unwrap();
        let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["queue_task", "complete_task", "queue_status"]);
        assert_eq!(list["id"], "a");
        let unknown = handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list" }), &q, "m", false).unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
    }

    #[test]
    fn queue_task_posts_with_origin_and_returns_the_id() {
        let q = Fake { reply: Some(Ok(json!({ "id": "r12" }))), ..Default::default() };
        let result = call(&q, "queue_task", json!({ "subject": "Fix X", "description": "Repo y, branch from origin/master" }));
        assert_eq!(result["isError"], false);
        assert!(result["content"][0]["text"].as_str().unwrap().contains("remote task r12"));
        let calls = q.calls.borrow();
        assert_eq!((calls[0].0.as_str(), calls[0].1.as_str()), ("POST", "/queue"));
        assert_eq!(calls[0].2, Some(json!({ "subject": "Fix X", "description": "Repo y, branch from origin/master", "origin": "pc-1" })));
    }

    #[test]
    fn complete_task_posts_machine_and_result() {
        let q = Fake::default();
        let result = call(&q, "complete_task", json!({ "id": 5, "result": "Pushed fix-x" }));
        assert_eq!(result["isError"], false);
        let calls = q.calls.borrow();
        assert_eq!(calls[0].1, "/queue/5/complete");
        assert_eq!(calls[0].2, Some(json!({ "machine": "pc-1", "result": "Pushed fix-x" })));
        drop(calls);
        assert_eq!(call(&q, "complete_task", json!({ "id": "../x", "result": "r" }))["isError"], true);
    }

    #[test]
    fn errors_come_back_as_tool_errors() {
        let q = Fake { reply: Some(Err("could not reach the queue".into())), ..Default::default() };
        let result = call(&q, "queue_status", json!({}));
        assert_eq!(result["isError"], true);
        assert_eq!(result["content"][0]["text"], "could not reach the queue");
        let missing = call(&Fake::default(), "queue_task", json!({ "subject": "s" }));
        assert_eq!(missing["isError"], true);
        assert!(missing["content"][0]["text"].as_str().unwrap().contains("`description` is required"));
        assert_eq!(call(&Fake::default(), "nope", json!({}))["isError"], true);
    }

    #[test]
    fn queue_status_lists_tasks() {
        let q = Fake { reply: Some(Ok(json!([{ "id": "1", "subject": "s", "status": "queued" }]))), ..Default::default() };
        let text = call(&q, "queue_status", json!({}))["content"][0]["text"].as_str().unwrap().to_string();
        assert!(text.contains("\"status\": \"queued\""));
        let empty = Fake { reply: Some(Ok(json!([]))), ..Default::default() };
        assert_eq!(call(&empty, "queue_status", json!({}))["content"][0]["text"], "The queue is empty.");
    }

    #[test]
    fn only_the_master_lead_gets_the_worker_team_tools() {
        let q = Fake::default();
        let names = |master| -> Vec<String> {
            let list = handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }), &q, "m", master).unwrap();
            list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(true), ["queue_task", "complete_task", "queue_status", "remote_teams", "start_remote_team", "stop_remote_team", "message_remote_lead"]);
        assert!(!names(false).iter().any(|n| n.contains("remote")));
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "start_remote_team", "arguments": { "machine": "win", "team": "T" } } });
        let refused = handle(&request, &q, "m", false).unwrap();
        assert_eq!(refused["result"]["isError"], true);
        assert!(q.calls.borrow().is_empty(), "a worker lead reaches nothing");
    }

    #[test]
    fn remote_team_tools_call_the_master() {
        let q = Fake::default();
        assert_eq!(call(&q, "start_remote_team", json!({ "machine": "win pc", "team": "My App" }))["isError"], false);
        assert_eq!(call(&q, "stop_remote_team", json!({ "machine": "win", "team": "T" }))["isError"], false);
        let sent = call(&q, "message_remote_lead", json!({ "machine": "win", "team": "T", "text": "q-2 is waiting" }));
        assert_eq!(sent["isError"], false);
        assert_eq!(call(&q, "message_remote_lead", json!({ "machine": "win", "team": "T" }))["isError"], true);
        assert_eq!(call(&q, "start_remote_team", json!({ "machine": "win" }))["isError"], true);
        let calls = q.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert_eq!((calls[0].0.as_str(), calls[0].1.as_str()), ("POST", "/remotes/win%20pc/My%20App/command"));
        assert_eq!(calls[0].2, Some(json!({ "action": "start_team" })));
        assert_eq!(calls[1].2, Some(json!({ "action": "stop_team" })));
        assert_eq!((calls[2].1.as_str(), calls[2].2.clone()), ("/remotes/win/T/command", Some(json!({ "action": "message_lead", "text": "q-2 is waiting" }))));
    }

    #[test]
    fn remote_teams_lists_the_workers() {
        let q = Fake { reply: Some(Ok(json!([{ "machine": "win", "team": "T", "running": false, "remote_control": true }]))), ..Default::default() };
        let text = call(&q, "remote_teams", json!({}))["content"][0]["text"].as_str().unwrap().to_string();
        assert!(text.contains("\"remote_control\": true") && text.contains("\"running\": false"));
        assert_eq!(q.calls.borrow()[0].1, "/remotes");
        let none = Fake { reply: Some(Ok(json!([]))), ..Default::default() };
        assert_eq!(call(&none, "remote_teams", json!({}))["content"][0]["text"], "No worker team has connected to this master.");
    }

    #[test]
    fn launch_args_name_the_role() {
        let env = |master| {
            let args = launch_args("http://h:1", "t", "m", master);
            let config: Value = serde_json::from_str(&args[1]).unwrap();
            config["mcpServers"]["crewdinator-queue"]["env"]["CREWDINATOR_QUEUE_ROLE"].as_str().unwrap().to_string()
        };
        assert_eq!((env(true).as_str(), env(false).as_str()), ("master", "worker"));
    }

    #[test]
    fn parses_plain_and_chunked_responses() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\n\r\n{\"id\":1}\nextra";
        assert_eq!(parse_response(plain).unwrap(), (200, "{\"id\":1}\n".into()));
        let chunked = b"HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"id\r\n5\r\n\":\"a\"\r\n1\r\n}\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), (201, "{\"id\":\"a\"}".into()));
        assert_eq!(parse_response(b"HTTP/1.1 401 Unauthorized\r\n\r\n").unwrap(), (401, String::new()));
    }

    #[test]
    fn http_round_trip_against_a_local_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{\"id\":42}").unwrap();
            request
        });
        let q = Http { url: format!("http://127.0.0.1:{port}"), token: "tok".into() };
        let reply = q.call("POST", "/queue", Some(&json!({ "subject": "s" }))).unwrap();
        assert_eq!(reply["id"], 42);
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /queue HTTP/1.1\r\n"));
        assert!(request.contains("Authorization: Bearer tok\r\n") && request.ends_with("{\"subject\":\"s\"}"));
    }
}

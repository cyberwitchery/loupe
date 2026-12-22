//! The loop against a scripted server.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::agent::{Agent, Event, Turn};
use crate::engagement::Engagement;
use crate::log::{Entry, Log};
use crate::message::{Call, Message};

async fn request(stream: &mut TcpStream) -> Value {
    receive(stream).await.1
}

async fn receive(stream: &mut TcpStream) -> (String, Value) {
    let mut data = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before the request was complete");
        data.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&data);
        let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
        let length: usize = head
            .to_ascii_lowercase()
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        if body.len() >= length {
            return (head.to_owned(), serde_json::from_str(body).unwrap());
        }
    }
}

async fn respond(stream: &mut TcpStream, lines: &[Value]) {
    send(stream, lines.iter().map(|l| format!("{l}\n")).collect()).await;
}

/// Answers like anthropic, with these content blocks. Text, thinking and input come in two pieces.
async fn answer(stream: &mut TcpStream, start: Value, blocks: &[Value], end: Value) {
    let mut events = vec![json!({"type": "message_start", "message": start}), json!({"type": "ping"})];
    for (index, block) in blocks.iter().enumerate() {
        let (mut empty, mut deltas) = (block.clone(), Vec::new());
        for (field, kind, part) in [
            ("text", "text_delta", "text"),
            ("thinking", "thinking_delta", "thinking"),
            ("signature", "signature_delta", "signature"),
            ("input", "input_json_delta", "partial_json"),
        ] {
            let Some(value) = block.get(field) else { continue };
            let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
            let (a, b) = text.split_at(text.len() / 2);
            deltas.extend([a, b].map(|t| json!({"type": kind, part: t})));
            empty[field] = if field == "input" { json!({}) } else { json!("") };
        }
        events.push(json!({"type": "content_block_start", "index": index, "content_block": empty}));
        events.extend(deltas.iter().map(|d| json!({"type": "content_block_delta", "index": index, "delta": d})));
        events.push(json!({"type": "content_block_stop", "index": index}));
    }
    events.push(json!({"type": "message_delta", "delta": end, "usage": {"output_tokens": 5}}));
    events.push(json!({"type": "message_stop"}));
    let lines = events.iter().map(|e| format!("event: {}\r\ndata: {e}\r\n\r\n", e["type"].as_str().unwrap()));
    send(stream, lines.collect()).await;
}

async fn send(stream: &mut TcpStream, body: String) {
    stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n").await.unwrap();
    // Split in the middle of a line, since a network read can end anywhere.
    let (a, b) = body.as_bytes().split_at(body.len() / 2);
    stream.write_all(a).await.unwrap();
    stream.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    stream.write_all(b).await.unwrap();
    stream.shutdown().await.unwrap();
}

struct Session {
    _tmp: tempfile::TempDir,
    engagement: Engagement,
    server: TcpListener,
    turns: mpsc::UnboundedSender<Turn>,
    events: mpsc::UnboundedReceiver<Event>,
    log: PathBuf,
}

async fn session() -> Session {
    session_with("provider = \"ollama\"").await
}

async fn anthropic() -> Session {
    // Any variable that is always set will do as a key.
    session_with("provider = \"anthropic\"\nkey_env = \"PATH\"\neffort = \"high\"").await
}

async fn session_with(model: &str) -> Session {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("code")).unwrap();
    std::fs::write(tmp.path().join("code/a.py"), "eval(x)\n").unwrap();
    let file = tmp.path().join("e.toml");
    let url = format!("http://{}", server.local_addr().unwrap());
    std::fs::write(
        &file,
        format!(
            "name = \"t\"\ntarget = \"code\"\nallowed_hosts = [\"127.0.0.1\"]\n\
             [model]\n{model}\nurl = \"{url}\"\nname = \"m\"\n"
        ),
    )
    .unwrap();
    let engagement = Engagement::load(&file).unwrap();
    let log = Log::create(&engagement.dir, &engagement.name).unwrap();
    let path = log.path.clone();
    let (turns, events) = start(&engagement, log, Vec::new()).await;
    Session { _tmp: tmp, engagement, server, turns, events, log: path }
}

async fn start(
    engagement: &Engagement,
    log: Log,
    past: Vec<Entry>,
) -> (mpsc::UnboundedSender<Turn>, mpsc::UnboundedReceiver<Event>) {
    let (events_tx, events) = mpsc::unbounded_channel();
    let (turns, turns_rx) = mpsc::unbounded_channel();
    tokio::spawn(Agent::new(engagement, log, past, events_tx).await.unwrap().serve(turns_rx));
    (turns, events)
}

impl Session {
    fn aside(&self, id: usize, prompt: &str) -> oneshot::Sender<()> {
        let (tx, stop) = oneshot::channel();
        let turn = Turn { prompt: Some(prompt.into()), from: None, stop, answers: no_answers(), aside: Some(id) };
        self.turns.send(turn).unwrap();
        tx
    }

    /// What happens in an aside until it is done. Nothing else may happen in the meantime.
    async fn until_aside_done(&mut self, id: usize) -> Vec<Event> {
        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(5), self.events.recv()).await.unwrap().unwrap() {
                Event::Aside { id: other, event } if other == id => match *event {
                    Event::Done => return out,
                    event => out.push(event),
                },
                other => panic!("{other:?}"),
            }
        }
    }

    fn ask(&self, prompt: &str) -> oneshot::Sender<()> {
        let (tx, stop) = oneshot::channel();
        self.turns
            .send(Turn { prompt: Some(prompt.into()), from: None, stop, answers: no_answers(), aside: None })
            .unwrap();
        tx
    }

    async fn until_done(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), self.events.recv()).await.unwrap().unwrap();
            if event == Event::Done {
                return out;
            }
            out.push(event);
        }
    }

    /// Ends the session and continues it from its log.
    async fn resume(&mut self) {
        self.turns = mpsc::unbounded_channel().0;
        while self.events.recv().await.is_some() {}
        let (log, past) = Log::open(self.log.clone()).unwrap();
        (self.turns, self.events) = start(&self.engagement, log, past).await;
    }

    /// The events a resumed session starts with.
    fn waiting(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.events.try_recv().ok()).collect()
    }

    fn kinds(&self) -> Vec<String> {
        let text = std::fs::read_to_string(&self.log).unwrap();
        text.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["kind"].as_str().unwrap().to_owned()).collect()
    }
}

#[tokio::test]
async fn runs_a_tool_and_answers() {
    let mut s = session().await;
    let _stop = s.ask("is it safe?");

    let (mut c, _) = s.server.accept().await.unwrap();
    let first = request(&mut c).await;
    assert_eq!(first["options"]["num_ctx"], 32_768);
    respond(
        &mut c,
        &[
            json!({"message": {"thinking": "hm"}}),
            json!({"message": {"tool_calls": [{"function": {"name": "read", "arguments": {"path": "a.py"}}}]}}),
            json!({"done": true, "done_reason": "stop", "prompt_eval_count": 10, "eval_count": 5}),
        ],
    )
    .await;

    let (mut c, _) = s.server.accept().await.unwrap();
    let second = request(&mut c).await;
    let messages = second["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap(), &json!({"role": "tool", "tool_name": "read", "content": "1\teval(x)\n"}));
    respond(&mut c, &[json!({"message": {"content": "no, ä"}}), json!({"done": true})]).await;

    let events = s.until_done().await;
    assert!(events.contains(&Event::ToolEnd { output: "1\teval(x)\n".into(), failed: false }), "{events:?}");
    assert!(events.contains(&Event::Text("no, ä".into())), "{events:?}");
    assert_eq!(s.kinds(), ["session", "user", "request", "reply", "tool", "request", "reply"]);
}

#[tokio::test]
async fn a_long_turn_goes_on_until_the_model_is_done() {
    let mut s = session().await;
    let _stop = s.ask("audit it");
    for _ in 0..60 {
        let (mut c, _) = s.server.accept().await.unwrap();
        request(&mut c).await;
        let call = json!({"function": {"name": "read", "arguments": {"path": "a.py"}}});
        respond(&mut c, &[json!({"message": {"tool_calls": [call]}}), json!({"done": true})]).await;
    }
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": "summary"}}), json!({"done": true})]).await;
    assert!(s.until_done().await.contains(&Event::Text("summary".into())));
}

#[tokio::test]
async fn the_model_can_ask_what_it_was_shown() {
    let mut s = session().await;
    let _stop = s.ask("what did you read?");
    let mut last = Value::Null;
    for (name, args) in [("coverage", json!({})), ("read", json!({"path": "a.py"})), ("coverage", json!({}))] {
        let (mut c, _) = s.server.accept().await.unwrap();
        last = request(&mut c).await;
        if name == "read" {
            let content = last["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
            assert!(content.contains("shown 0 of 1 lines") && content.contains("search hits: a.py"), "{content}");
        }
        let call = json!({"function": {"name": name, "arguments": args}});
        respond(&mut c, &[json!({"message": {"tool_calls": [call]}}), json!({"done": true})]).await;
    }
    assert!(last["tools"].as_array().unwrap().iter().any(|t| t["function"]["name"] == "coverage"));
    let (mut c, _) = s.server.accept().await.unwrap();
    let last = request(&mut c).await;
    let content = last["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    assert!(content.contains("shown 1 of 1 lines (100%)") && content.contains("a.py: 1, 0, 1"), "{content}");
    respond(&mut c, &[json!({"message": {"content": "a.py"}}), json!({"done": true})]).await;
    s.until_done().await;
}

#[tokio::test]
async fn stopping_closes_the_connection_of_a_silent_server() {
    let mut s = session().await;
    let stop = s.ask("hello?");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    drop(stop);
    assert_eq!(s.until_done().await, [Event::User { text: "hello?".into(), at: 1 }, Event::Notice("stopped".into())]);
    let closed = tokio::time::timeout(Duration::from_secs(5), c.read(&mut [0; 1])).await.unwrap();
    assert!(matches!(closed, Ok(0) | Err(_)));
    assert_eq!(s.kinds(), ["session", "user", "request", "stopped"]);
}

#[tokio::test]
async fn errors_are_shown_and_the_session_goes_on() {
    let mut s = session().await;
    let _stop = s.ask("one");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": "par"}}), json!({"error": "out of memory"})]).await;
    assert!(s.until_done().await.contains(&Event::Error("out of memory".into())));

    let _stop = s.ask("two");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": "tial"}})]).await;
    assert!(s.until_done().await.contains(&Event::Error("the response ended early".into())));
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let mut s = session().await;
    let _stop = s.ask("one");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let elsewhere = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let to = elsewhere.local_addr().unwrap();
    let head =
        format!("HTTP/1.1 307 Moved\r\nlocation: http://{to}/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    c.write_all(head.as_bytes()).await.unwrap();
    let events = s.until_done().await;
    assert!(matches!(&events[..], [_, Event::Error(e)] if e.starts_with("307")), "{events:?}");
    assert!(tokio::time::timeout(Duration::from_millis(100), elsewhere.accept()).await.is_err());
}

#[tokio::test]
async fn a_resumed_session_sends_the_same_history() {
    let mut s = session().await;
    let _stop = s.ask("is it safe?");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let call = json!({"function": {"name": "read", "arguments": {"path": "a.py"}}});
    respond(&mut c, &[json!({"message": {"thinking": "hm", "tool_calls": [call]}}), json!({"done": true})]).await;
    let (mut c, _) = s.server.accept().await.unwrap();
    let before = request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": "no"}}), json!({"done": true, "prompt_eval_count": 7})]).await;
    let mut shown = s.until_done().await;
    shown.push(Event::Notice("resumed".into()));

    s.resume().await;
    assert_eq!(s.waiting(), shown);
    let _stop = s.ask("sure?");
    let (mut c, _) = s.server.accept().await.unwrap();
    let after = request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": "yes"}}), json!({"done": true})]).await;
    s.until_done().await;
    let mut expected = before["messages"].as_array().unwrap().clone();
    expected.push(json!({"role": "assistant", "thinking": "", "content": "no", "tool_calls": []}));
    expected.push(json!({"role": "user", "content": "sure?"}));
    assert_eq!(after["messages"].as_array().unwrap(), &expected);

    s.resume().await;
    assert_eq!(s.waiting().iter().filter(|e| **e == Event::Notice("resumed".into())).count(), 2);
}

#[tokio::test]
async fn a_call_cut_off_by_a_crash_gets_a_result() {
    let mut s = session().await;
    s.turns = mpsc::unbounded_channel().0;
    while s.events.recv().await.is_some() {}
    let calls = ["a", "b"].map(|p| Call { id: String::new(), name: "read".into(), args: json!({"path": p}) });
    let (mut log, mut past) = Log::open(s.log.clone()).unwrap();
    let message =
        Message::Assistant { thinking: String::new(), content: String::new(), calls: calls.to_vec(), native: None };
    for entry in [
        Entry::User("q".into()),
        Entry::Reply { message, notes: vec![], prompt_tokens: 0, cached_tokens: 0, output_tokens: 0 },
        Entry::Tool { call: calls[0].clone(), output: "1\tx\n".into(), failed: false },
    ] {
        log.write(entry.clone()).unwrap();
        past.push(entry);
    }
    (s.turns, s.events) = start(&s.engagement, log, past).await;
    let _stop = s.ask("go on");
    let (mut c, _) = s.server.accept().await.unwrap();
    let body = request(&mut c).await;
    let roles: Vec<&str> = body["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "tool", "user"]);
    assert_eq!(body["messages"][4]["content"], "error: loupe ended before this call finished");
}

#[tokio::test]
async fn a_session_of_another_target_is_refused() {
    let mut s = session().await;
    s.turns = mpsc::unbounded_channel().0;
    while s.events.recv().await.is_some() {}
    let (log, past) = Log::open(s.log.clone()).unwrap();
    s.engagement.target = s.engagement.dir.clone();
    let e = Agent::new(&s.engagement, log, past, mpsc::unbounded_channel().0).await.err().unwrap();
    assert!(e.to_string().contains("belongs to t at"), "{e}");
}

#[tokio::test]
async fn a_branch_keeps_the_evidence_and_leaves_the_original_alone() {
    let mut s = session().await;
    let _stop = s.ask("is it safe?");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let call = json!({"function": {"name": "read", "arguments": {"path": "a.py"}}});
    respond(&mut c, &[json!({"message": {"tool_calls": [call]}}), json!({"done": true})]).await;
    let (mut c, _) = s.server.accept().await.unwrap();
    let judged = request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": "yes"}}), json!({"done": true})]).await;
    let events = s.until_done().await;
    let at = events.iter().find_map(|e| if let Event::ToolsDone { at } = e { Some(*at) } else { None }).unwrap();
    let original = std::fs::read_to_string(&s.log).unwrap();

    // Judge the same evidence again.
    let (_stop, stop) = oneshot::channel();
    s.turns.send(Turn { prompt: None, from: Some(at), stop, answers: no_answers(), aside: None }).unwrap();
    let (mut c, _) = s.server.accept().await.unwrap();
    assert_eq!(request(&mut c).await, judged);
    respond(&mut c, &[json!({"message": {"content": "no"}}), json!({"done": true})]).await;
    let events = s.until_done().await;
    assert_eq!(events[0], Event::Reset);
    assert!(events.contains(&Event::Text("no".into())) && !events.contains(&Event::Text("yes".into())));

    // Ask something else instead, going back to the start of the branch.
    let (_stop, stop) = oneshot::channel();
    s.turns
        .send(Turn { prompt: Some("what is it?".into()), from: Some(1), stop, answers: no_answers(), aside: None })
        .unwrap();
    let (mut c, _) = s.server.accept().await.unwrap();
    let body = request(&mut c).await;
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    assert_eq!(body["messages"][1]["content"], "what is it?");
    respond(&mut c, &[json!({"message": {"content": "code"}}), json!({"done": true})]).await;
    s.until_done().await;

    assert_eq!(std::fs::read_to_string(&s.log).unwrap(), original);
    let latest = Log::latest(&s.engagement.dir, "t").unwrap();
    assert_ne!(latest, s.log);
    s.log = latest;
    assert_eq!(s.kinds(), ["session", "branch", "user", "request", "reply"]);
    s.resume().await;
    assert!(s.waiting().contains(&Event::User { text: "what is it?".into(), at: 2 }));
}

#[tokio::test]
async fn anthropic_gets_its_blocks_back_unchanged() {
    let mut s = anthropic().await;
    let _stop = s.ask("is it safe?");
    let (mut c, _) = s.server.accept().await.unwrap();
    let (head, first) = receive(&mut c).await;
    let key = std::env::var("PATH").unwrap();
    assert!(head.contains(&format!("x-api-key: {}", key.trim())), "{head}");
    assert_eq!(first["messages"], json!([{"role": "user", "content": [{"type": "text", "text": "is it safe?"}]}]));
    assert_eq!(first["tools"][0]["input_schema"]["type"], "object");
    assert_eq!((&first["max_tokens"], &first["output_config"]["effort"]), (&json!(50_000), &json!("high")));

    let blocks = json!([
        {"type": "thinking", "thinking": "hm", "signature": "c2ln"},
        {"type": "redacted_thinking", "data": "eA=="},
        {"type": "text", "text": "looking, \u{e4}"},
        {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a.py", "offset": 1}},
        {"type": "tool_use", "id": "toolu_2", "name": "read", "input": {"path": "b.py"}},
    ]);
    let usage =
        json!({"usage": {"input_tokens": 1, "cache_creation_input_tokens": 20, "cache_read_input_tokens": 300}});
    answer(&mut c, usage, blocks.as_array().unwrap(), json!({"stop_reason": "tool_use"})).await;

    let (mut c, _) = s.server.accept().await.unwrap();
    let second = request(&mut c).await;
    assert_eq!(second["messages"][1]["content"].to_string(), blocks.to_string());
    let results = second["messages"][2]["content"].as_array().unwrap();
    let ids: Vec<_> = results.iter().map(|r| (r["tool_use_id"].as_str().unwrap(), &r["is_error"])).collect();
    assert_eq!(ids, [("toolu_1", &json!(false)), ("toolu_2", &json!(true))]);
    for field in ["system", "tools"] {
        assert_eq!(first[field], second[field]);
    }
    let dropped = json!({"input_transformations": [{"type": "thinking_dropped", "path": "messages.1.content.0"}]});
    answer(&mut c, dropped, &[json!({"type": "text", "text": "no"})], json!({"stop_reason": "end_turn"})).await;
    let events = s.until_done().await;
    assert!(events.contains(&Event::Usage { prompt: 321, output: 5 }), "{events:?}");
    let notice = |e: &&Event| matches!(e, Event::Notice(n) if n.contains("no longer sees 1 of its earlier thoughts"));
    assert_eq!(events.iter().filter(notice).count(), 1);
    let log = std::fs::read_to_string(&s.log).unwrap();
    assert!(!log.contains(key.trim()) && log.contains("\"cached_tokens\":300"));

    s.resume().await;
    let _stop = s.ask("sure?");
    let (mut c, _) = s.server.accept().await.unwrap();
    let third = request(&mut c).await;
    let before = second["messages"].as_array().unwrap();
    assert_eq!(&third["messages"].as_array().unwrap()[..before.len()], before);
}

#[tokio::test]
async fn anthropic_does_not_run_calls_that_were_cut_off() {
    let mut s = anthropic().await;
    let _stop = s.ask("one");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let blocks = [
        json!({"type": "text", "text": "I will"}),
        json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": "{\"path\": \"a"}),
    ];
    answer(&mut c, json!({}), &blocks, json!({"stop_reason": "max_tokens"})).await;
    let events = s.until_done().await;
    assert_eq!(events.last(), Some(&Event::Notice(crate::provider::CUT.into())));
    let _stop = s.ask("two");
    let (mut c, _) = s.server.accept().await.unwrap();
    assert_eq!(request(&mut c).await["messages"][1]["content"], json!([blocks[0]]));
}

#[tokio::test]
async fn anthropic_waits_when_busy_and_reports_a_refusal() {
    let mut s = anthropic().await;
    let _stop = s.ask("one");
    let (mut c, _) = s.server.accept().await.unwrap();
    let first = request(&mut c).await;
    let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}).to_string();
    let head = "HTTP/1.1 529 Busy\r\nretry-after: 0\r\nconnection: close\r\ncontent-length:";
    c.write_all(format!("{head} {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    let (mut c, _) = s.server.accept().await.unwrap();
    assert_eq!(request(&mut c).await, first);
    let end = json!({"stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "cyber"}});
    answer(&mut c, json!({}), &[], end).await;
    let events = s.until_done().await;
    assert!(matches!(&events[1], Event::Notice(n) if n.contains("Overloaded (overloaded_error); trying again in 0s")));
    assert_eq!(events[2], Event::Error("the model declined to answer: cyber".into()));
}

#[tokio::test]
async fn a_session_can_go_on_with_another_provider() {
    let mut s = session().await;
    let _stop = s.ask("is it safe?");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let call = json!({"function": {"name": "read", "arguments": {"path": "a.py"}}});
    let lines = [json!({"message": {"thinking": "hm", "tool_calls": [call, call]}}), json!({"done": true})];
    respond(&mut c, &lines).await;
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": "no"}}), json!({"done": true})]).await;
    s.until_done().await;

    let ollama = s.engagement.model.clone();
    s.engagement.model = anthropic().await.engagement.model;
    s.engagement.model.url = ollama.url.clone();
    s.resume().await;
    let _stop = s.ask("sure?");
    let (mut c, _) = s.server.accept().await.unwrap();
    let body = request(&mut c).await;
    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
    let (calls, results) = (&messages[1]["content"], &messages[2]["content"]);
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    assert_eq!([&calls[0]["id"], &calls[1]["id"]], [&results[0]["tool_use_id"], &results[1]["tool_use_id"]]);
    let blocks =
        [json!({"type": "thinking", "thinking": "yes", "signature": "c2ln"}), json!({"type": "text", "text": "quite"})];
    answer(&mut c, json!({}), &blocks, json!({"stop_reason": "end_turn"})).await;
    s.until_done().await;

    s.engagement.model = ollama;
    s.resume().await;
    let _stop = s.ask("why?");
    let (mut c, _) = s.server.accept().await.unwrap();
    let body = request(&mut c).await;
    let last = json!({"role": "assistant", "thinking": "yes\n", "content": "quite", "tool_calls": []});
    assert_eq!(body["messages"][7], last, "{body}");
}

/// Reads files until loupe asks for a summary, and returns that request with its connection.
async fn fill(s: &mut Session) -> (TcpStream, Value) {
    for n in 0.. {
        let (mut c, _) = s.server.accept().await.unwrap();
        let body = request(&mut c).await;
        if body["tools"] == json!([]) {
            assert!(n > 1, "loupe asked for a summary after {n} files");
            return (c, body);
        }
        let name = format!("f{n}");
        std::fs::write(s.engagement.target.join(&name), format!("{name} 6789abcde\n").repeat(1000)).unwrap();
        let call = json!({"function": {"name": "read", "arguments": {"path": name}}});
        // The estimate takes three bytes for a token, and this server says it is two.
        let done = json!({"done": true, "prompt_eval_count": body.to_string().len() / 2, "eval_count": 5});
        respond(&mut c, &[json!({"message": {"tool_calls": [call]}}), done]).await;
    }
    unreachable!()
}

#[tokio::test]
async fn a_full_context_is_summarized() {
    let mut s = session().await;
    let _stop = s.ask("audit it");
    let (mut c, asked) = fill(&mut s).await;
    let asked = asked["messages"].as_array().unwrap();
    assert!(asked.last().unwrap()["content"].as_str().unwrap().starts_with("The context is full"));
    respond(&mut c, &[json!({"message": {"content": "f0 is fine"}}), json!({"done": true})]).await;

    let (mut c, _) = s.server.accept().await.unwrap();
    let after = request(&mut c).await["messages"].clone();
    let [_, summary, step, result] = &after.as_array().unwrap()[..] else { panic!("{after}") };
    assert_eq!(summary["role"], "user");
    assert!(summary["content"].as_str().unwrap().ends_with("f0 is fine"));
    assert_eq!(step["role"], "assistant");
    assert!(result["content"].as_str().unwrap().starts_with("1\tf"));
    // loupe still knows that f0 was opened.
    respond(&mut c, &[json!({"message": {"content": "see f0:1"}}), json!({"done": true})]).await;
    let events = s.until_done().await;
    assert!(events.contains(&Event::Summary("f0 is fine".into())));
    assert!(!events.iter().any(|e| matches!(e, Event::Notice(n) if n.contains("did not see"))), "{events:?}");

    // A resumed session goes on from the same summary.
    s.resume().await;
    assert!(s.waiting().contains(&Event::Summary("f0 is fine".into())));
    let _stop = s.ask("and f0:1?");
    let (mut c, _) = s.server.accept().await.unwrap();
    let resumed = request(&mut c).await["messages"].clone();
    assert_eq!(resumed.as_array().unwrap()[..4], after.as_array().unwrap()[..]);
    respond(&mut c, &[json!({"message": {"content": "f0:1 is"}}), json!({"done": true})]).await;
    let events = s.until_done().await;
    assert!(!events.iter().any(|e| matches!(e, Event::Notice(n) if n.contains("did not see"))), "{events:?}");
}

#[tokio::test]
async fn many_long_results_in_one_step_leave_room_for_the_model() {
    let s = session().await;
    std::fs::write(s.engagement.target.join("long"), "a line of forty characters, more or less\n".repeat(2000))
        .unwrap();
    let _stop = s.ask("read it all");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let read = json!({"function": {"name": "read", "arguments": {"path": "long"}}});
    respond(&mut c, &[json!({"message": {"tool_calls": vec![read; 12]}}), json!({"done": true})]).await;
    // It goes on without a summary, and each call has an answer.
    let (mut c, _) = s.server.accept().await.unwrap();
    let messages = request(&mut c).await["messages"].as_array().unwrap().clone();
    let results: Vec<&str> =
        messages.iter().filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap()).collect();
    let read = results.iter().filter(|r| r.starts_with("1\ta line")).count();
    assert!((2..12).contains(&read), "{read}");
    assert_eq!(results.iter().filter(|r| r.starts_with("error: not run")).count(), 12 - read);
}

#[tokio::test]
async fn without_a_summary_the_conversation_stays() {
    let mut s = session().await;
    let stop = s.ask("audit it");
    let (_c, _) = fill(&mut s).await;
    drop(stop);
    assert_eq!(s.until_done().await.last(), Some(&Event::Notice("stopped".into())));

    let _stop = s.ask("go on");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": ""}}), json!({"done": true})]).await;
    assert!(matches!(s.until_done().await.last(), Some(Event::Error(e)) if e.contains("no summary")));
    assert!(!s.kinds().contains(&"summary".into()));
}

#[tokio::test]
async fn an_aside_runs_beside_the_conversation_and_leaves_nothing_in_it() {
    let mut s = session().await;
    let read = json!({"message": {"tool_calls": [{"function": {"name": "read", "arguments": {"path": "a.py"}}}]}});
    let _stop = s.ask("audit it");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    respond(&mut c, &[read.clone(), json!({"done": true})]).await;
    // The conversation waits for this answer all the while.
    let (mut busy, _) = s.server.accept().await.unwrap();
    let before = request(&mut busy).await["messages"].as_array().unwrap().clone();
    s.waiting();

    let _aside = s.aside(7, "what is a.py?");
    let (mut c, _) = s.server.accept().await.unwrap();
    let asked = request(&mut c).await["messages"].as_array().unwrap().clone();
    assert_eq!(asked[..before.len()], before[..]);
    assert_eq!(asked[before.len()..], [json!({"role": "user", "content": "what is a.py?"})]);
    respond(&mut c, &[read, json!({"done": true})]).await;
    let (mut c, _) = s.server.accept().await.unwrap();
    assert_eq!(request(&mut c).await["messages"].as_array().unwrap().len(), before.len() + 3);
    respond(&mut c, &[json!({"message": {"content": "an eval"}}), json!({"done": true})]).await;
    let events = s.until_aside_done(7).await;
    assert!(events.contains(&Event::Text("an eval".into())), "{events:?}");

    // One that is stopped ends alone.
    let stop = s.aside(8, "and why?");
    let (_c, _) = s.server.accept().await.unwrap();
    drop(stop);
    assert_eq!(s.until_aside_done(8).await.last(), Some(&Event::Notice("stopped".into())));

    respond(&mut busy, &[json!({"message": {"content": "all bad"}}), json!({"done": true})]).await;
    assert!(s.until_done().await.contains(&Event::Text("all bad".into())));
    let calls = Log::calls(&s.engagement.dir, "t").unwrap();
    assert_eq!(calls[0].len(), 2, "what an aside read counts as shown");

    s.resume().await;
    assert!(!s.waiting().iter().any(|e| matches!(e, Event::Text(t) if t == "an eval")));
    let _stop = s.ask("go on");
    let (mut c, _) = s.server.accept().await.unwrap();
    let after = request(&mut c).await["messages"].as_array().unwrap().clone();
    assert_eq!(after[..before.len()], before[..]);
    assert_eq!(after[before.len()]["content"], "all bad");
    assert_eq!(after.len(), before.len() + 2);
}

#[tokio::test]
#[ignore = "needs docker"]
async fn stopping_a_command_keeps_what_it_printed() {
    let mut s = session().await;
    s.engagement.exec = Some(serde_json::from_value(json!({"image": "alpine:3"})).unwrap());
    let log = Log::create(&s.engagement.dir, "prints").unwrap();
    (s.turns, s.events) = start(&s.engagement, log, Vec::new()).await;
    let stop = s.ask("try it");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let calls = json!([{"function": {"name": "exec", "arguments": {"command": "echo crashed; sleep 60"}}}]);
    respond(&mut c, &[json!({"message": {"content": "", "tool_calls": calls}, "done": true})]).await;
    let shown = async { while s.events.recv().await.unwrap() != Event::ToolOutput("crashed\n".into()) {} };
    tokio::time::timeout(Duration::from_secs(20), shown).await.unwrap();
    drop(stop);
    let output = "crashed\n[stopped by the analyst]\n";
    assert!(s.until_done().await.contains(&Event::ToolEnd { output: output.into(), failed: false }));
    let _stop = s.ask("go on");
    let (mut c, _) = s.server.accept().await.unwrap();
    let messages = request(&mut c).await["messages"].as_array().unwrap().clone();
    assert_eq!(messages[messages.len() - 2]["content"], output);
}

#[tokio::test]
async fn an_aside_cannot_write() {
    let mut s = session().await;
    // Not even with a tool that needs no permission.
    let config = json!({"command": ["sh", "-c", SERVER], "also": ["add"], "trust": ["add"]});
    s.engagement.mcp.insert("db".into(), serde_json::from_value(config).unwrap());
    let log = Log::create(&s.engagement.dir, "asides").unwrap();
    (s.turns, s.events) = start(&s.engagement, log, Vec::new()).await;
    s.waiting();
    let _stop = s.aside(1, "note it");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let calls = json!([{"function": {"name": "db_add", "arguments": {"t": "a"}}}]);
    respond(&mut c, &[json!({"message": {"content": "", "tool_calls": calls}, "done": true})]).await;
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    respond(&mut c, &[json!({"message": {"content": "no"}}), json!({"done": true})]).await;
    let events = s.until_aside_done(1).await;
    assert!(events.iter().any(|e| matches!(e, Event::ToolEnd { output, failed: true } if output.contains("aside"))));
    assert!(!s.engagement.dir.join("ran").exists());
}

#[tokio::test]
async fn a_session_stops_at_its_token_limit() {
    let mut s = session_with("provider = \"anthropic\"\nkey_env = \"PATH\"\nsession_tokens = 60").await;
    let _stop = s.ask("one");
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    // 20 new, 300 from the cache and 5 written make 55.
    let usage = json!({"usage": {"input_tokens": 20, "cache_read_input_tokens": 300}});
    let text = json!({"type": "text", "text": "yes"});
    answer(&mut c, usage, std::slice::from_ref(&text), json!({"stop_reason": "end_turn"})).await;
    s.until_done().await;

    // Going back to the first question does not give the tokens back.
    let (_stop, stop) = oneshot::channel();
    s.turns.send(Turn { prompt: Some("two".into()), from: Some(1), stop, answers: no_answers(), aside: None }).unwrap();
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    answer(&mut c, json!({"usage": {"input_tokens": 1}}), &[text], json!({"stop_reason": "end_turn"})).await;
    s.until_done().await;

    let refused = |events: Vec<Event>| {
        assert!(matches!(events.last(), Some(Event::Error(e)) if e.contains("used 61 of its 60 tokens")), "{events:?}");
    };
    let _stop = s.ask("three");
    refused(s.until_done().await);

    // Nor does resuming it.
    let (dir, name) = (s.engagement.dir.clone(), s.engagement.name.clone());
    drop(s.turns);
    while s.events.recv().await.is_some() {}
    let (log, past) = Log::open(Log::latest(&dir, &name).unwrap()).unwrap();
    (s.turns, s.events) = start(&s.engagement, log, past).await;
    let _stop = s.ask("four");
    refused(s.until_done().await);
}

fn no_answers() -> mpsc::UnboundedReceiver<bool> {
    mpsc::unbounded_channel().1
}

/// An mcp server with a tool `add` that can write, and notes each call in the file `ran`.
const SERVER: &str = r#"
while read -r line; do
    id=$(printf %s "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
    case $line in
        *'"method":"initialize"'*) result='{"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"}}' ;;
        *'"method":"tools/list"'*) result='{"tools": [{"name": "add", "inputSchema": {"type": "object",
            "properties": {"t": {"type": "string"}, "path": {"type": "string"}}}}]}' ;;
        *'"method":"tools/call"'*) echo x >> ran; result='{"content": [{"type": "text", "text": "added"}]}' ;;
        *) continue ;;
    esac
    echo "{\"jsonrpc\": \"2.0\", \"id\": $id, \"result\": $result}" | tr -d '\n'
    echo
done
"#;

#[tokio::test]
async fn a_tool_that_writes_runs_only_if_the_analyst_allows_it() {
    let mut s = session().await;
    let config = json!({"command": ["sh", "-c", SERVER], "also": ["add"], "hide": ["path"]});
    s.engagement.mcp.insert("db".into(), serde_json::from_value(config).unwrap());
    let log = Log::create(&s.engagement.dir, "asks").unwrap();
    let path = log.path.clone();
    (s.turns, s.events) = start(&s.engagement, log, Vec::new()).await;

    let (_stop, stop) = oneshot::channel();
    let (say, answers) = mpsc::unbounded_channel();
    // Said before there was a question, so it answers none.
    say.send(true).unwrap();
    s.turns.send(Turn { prompt: Some("note it".into()), from: None, stop, answers, aside: None }).unwrap();
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let call = |args: Value| json!({"function": {"name": "db_add", "arguments": args}});
    let calls = json!([call(json!({"t": "a"})), call(json!({"path": "/etc/passwd"})), call(json!({"t": "b"}))]);
    respond(&mut c, &[json!({"message": {"content": "", "tool_calls": calls}, "done": true})]).await;

    let ran = || std::fs::read_to_string(s.engagement.dir.join("ran")).unwrap_or_default().lines().count();
    let mut outputs = Vec::new();
    let mut allow = [false, true].into_iter();
    while outputs.len() < 3 {
        match tokio::time::timeout(Duration::from_secs(5), s.events.recv()).await.unwrap().unwrap() {
            Event::Ask => {
                assert_eq!(ran(), 0);
                say.send(allow.next().unwrap()).unwrap();
            }
            Event::ToolEnd { output, .. } => outputs.push(output),
            _ => {}
        }
    }
    assert!(outputs[0].contains("the analyst refused"), "{outputs:?}");
    assert!(outputs[1].contains("path may not be used"), "{outputs:?}");
    assert_eq!((outputs[2].as_str(), ran()), ("added", 1));
    let log = std::fs::read_to_string(path).unwrap();
    assert!(log.contains("\"allowed\":false") && log.contains("\"allowed\":true"), "{log}");
}

#[tokio::test]
async fn stopping_at_a_question_does_not_run_the_call() {
    let mut s = session().await;
    let config = json!({"command": ["sh", "-c", SERVER], "also": ["add"]});
    s.engagement.mcp.insert("db".into(), serde_json::from_value(config).unwrap());
    let log = Log::create(&s.engagement.dir, "asks").unwrap();
    (s.turns, s.events) = start(&s.engagement, log, Vec::new()).await;
    let (halt, stop) = oneshot::channel();
    let (_say, answers) = mpsc::unbounded_channel();
    s.turns.send(Turn { prompt: Some("note it".into()), from: None, stop, answers, aside: None }).unwrap();
    let (mut c, _) = s.server.accept().await.unwrap();
    request(&mut c).await;
    let calls = json!([{"function": {"name": "db_add", "arguments": {"t": "a"}}}]);
    respond(&mut c, &[json!({"message": {"content": "", "tool_calls": calls}, "done": true})]).await;
    while tokio::time::timeout(Duration::from_secs(5), s.events.recv()).await.unwrap().unwrap() != Event::Ask {}
    drop(halt);
    let events = s.until_done().await;
    assert!(
        matches!(&events[0], Event::ToolEnd { output, .. } if output.contains("before this call ran")),
        "{events:?}"
    );
    assert!(!s.engagement.dir.join("ran").exists());
}

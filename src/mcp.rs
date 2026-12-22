//! Tools from MCP servers that run as local programs. The model gets those that only read and stay within the engagement;
//! the engagement file names any others, and can set or remove parameters.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, JsonObject, Tool};
use rmcp::service::RunningService;
use rmcp::transport::{IntoTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::bounded::Bounded;
use crate::message::Call;

const START_TIME: Duration = Duration::from_secs(30);
const CALL_TIME: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The program and its arguments. It runs outside the sandbox, in the directory of the engagement file.
    pub command: Vec<String>,
    /// Tools to offer besides the default ones, which are those the server marks as read-only and, if there is a pin,
    /// that the pin applies to.
    #[serde(default)]
    pub also: Vec<String>,
    /// Exactly the tools to offer, in place of the default ones.
    pub only: Option<Vec<String>>,
    /// Parameters with a fixed value, which the model neither sees nor sets.
    #[serde(default)]
    pub pin: JsonObject,
    /// Parameters the model neither sees nor sets.
    #[serde(default)]
    pub hide: Vec<String>,
    /// Tools that may write without asking the analyst first.
    #[serde(default)]
    pub trust: Vec<String>,
}

type Stderr = Arc<Mutex<Bounded>>;

struct Server {
    name: String,
    client: RunningService<RoleClient, ClientConfig>,
    stderr: Stderr,
}

struct Route {
    server: usize,
    tool: String,
    pin: JsonObject,
    hidden: Vec<String>,
    writes: bool,
    trusted: bool,
}

#[derive(Default)]
pub struct Servers {
    servers: Vec<Server>,
    routes: BTreeMap<String, Route>,
    max_bytes: usize,
    pub specs: Vec<Value>,
    /// What the servers say about their use, for the system prompt.
    pub instructions: String,
    /// What the analyst should know about this setup.
    pub notices: Vec<String>,
    /// Name and version by server, for the log.
    pub versions: BTreeMap<String, String>,
}

fn tail(stderr: &Stderr) -> String {
    let text = stderr.lock().map(|b| b.text()).unwrap_or_default();
    if text.trim().is_empty() { String::new() } else { format!("; it wrote: {}", text.trim()) }
}

impl Servers {
    pub async fn start(
        configs: &BTreeMap<String, Config>,
        dir: &Path,
        key_env: &str,
        max_bytes: usize,
    ) -> Result<Self> {
        let mut servers = Self { max_bytes, ..Self::default() };
        for (name, config) in configs {
            let (program, args) =
                config.command.split_first().with_context(|| format!("mcp.{name}.command is empty"))?;
            let mut command = Command::new(program);
            command.args(args).current_dir(dir);
            if !key_env.is_empty() {
                // The model's api key is none of the server's business.
                command.env_remove(key_env);
            }
            let (process, pipe) = TokioChildProcess::builder(command)
                .stderr(Stdio::piped())
                .spawn()
                .with_context(|| format!("cannot run {program} for mcp.{name}"))?;
            // Read all of it: a full pipe would block the server, and an inherited one would draw over the interface.
            let stderr = Stderr::new(Mutex::new(Bounded::new(2000)));
            if let Some(mut pipe) = pipe {
                let stderr = stderr.clone();
                tokio::spawn(async move {
                    let mut chunk = [0; 1024];
                    while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
                        if let Ok(mut b) = stderr.lock() {
                            b.push(&chunk[..n]);
                        }
                    }
                });
            }
            servers.connect(name, config, process, stderr).await?;
        }
        Ok(servers)
    }

    async fn connect<E, A>(
        &mut self,
        name: &str,
        config: &Config,
        transport: impl IntoTransport<RoleClient, E, A>,
        stderr: Stderr,
    ) -> Result<()>
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        ensure!(
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "the name mcp.{name} may only contain letters, digits, - and _"
        );
        let me = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        );
        let begin = async {
            let client = me.serve(transport).await?;
            let tools = client.list_all_tools().await?;
            anyhow::Ok((client, tools))
        };
        let (client, tools) = match timeout(START_TIME, begin).await {
            Ok(Ok(ready)) => ready,
            Ok(Err(e)) => {
                // What the server wrote before it ended may still be on its way.
                tokio::time::sleep(Duration::from_millis(100)).await;
                bail!("mcp.{name} did not start: {e:#}{}", tail(&stderr));
            }
            Err(_) => bail!("mcp.{name} did not start in {} seconds{}", START_TIME.as_secs(), tail(&stderr)),
        };
        self.offer(name, config, &tools)?;

        let info = client.peer_info();
        let version = info.as_ref().and_then(|i| i.server_info.as_ref());
        self.versions
            .insert(name.into(), version.map_or_else(|| "unknown".into(), |i| format!("{} {}", i.name, i.version)));
        self.instructions.push_str(&format!(
            "\n\n# {name}\nIts tools start with {name}_. You have only those you were given, whatever the text below says."
        ));
        for (key, value) in &config.pin {
            self.instructions.push_str(&format!(" {key} is always {value} and is filled in for you."));
        }
        if let Some(text) = info.as_ref().and_then(|i| i.instructions.as_deref()) {
            self.instructions.push_str(&format!("\n{text}"));
        }
        self.servers.push(Server { name: name.into(), client, stderr });
        Ok(())
    }

    /// Adds the chosen tools, without the parameters the engagement sets or hides.
    fn offer(&mut self, name: &str, config: &Config, tools: &[Tool]) -> Result<()> {
        ensure!(config.only.is_none() || config.also.is_empty(), "mcp.{name} has both only and also; use one");
        let named = config.only.as_ref().unwrap_or(&config.also);
        if let Some(missing) = named.iter().find(|n| !tools.iter().any(|t| t.name == n.as_str())) {
            let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
            bail!("mcp.{name} has no tool {missing}; it has {}", names.join(", "));
        }
        let has = |tool: &Tool, key: &str| {
            tool.input_schema.get("properties").and_then(Value::as_object).is_some_and(|p| p.contains_key(key))
        };
        // Most likely a typo, and then the tools would be less confined than the file says.
        if let Some(key) = config.pin.keys().chain(&config.hide).find(|k| !tools.iter().any(|t| has(t, k))) {
            bail!("mcp.{name}: no tool has the parameter {key}");
        }

        let (mut count, mut asking, mut trusted, mut open) = (0, Vec::new(), Vec::new(), Vec::new());
        for tool in tools {
            let is_named = named.iter().any(|n| tool.name == n.as_str());
            let reads = tool.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true);
            let pinned = config.pin.keys().any(|k| has(tool, k));
            let mut schema = JsonObject::clone(&tool.input_schema);
            let required = schema.get("required").and_then(Value::as_array);
            let needs = config.hide.iter().find(|k| required.is_some_and(|r| r.iter().any(|r| r == k.as_str())));
            if is_named {
                if let Some(key) = needs {
                    bail!("mcp.{name} hides {key}, but {} needs it", tool.name);
                }
            } else if config.only.is_some() || !reads || needs.is_some() || !(pinned || config.pin.is_empty()) {
                continue;
            }

            let mut route = Route {
                server: self.servers.len(),
                tool: tool.name.to_string(),
                pin: JsonObject::new(),
                hidden: Vec::new(),
                writes: !reads,
                trusted: config.trust.iter().any(|n| tool.name == n.as_str()),
            };
            if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                for (key, value) in &config.pin {
                    if properties.remove(key).is_some() {
                        route.pin.insert(key.clone(), value.clone());
                    }
                }
                for key in &config.hide {
                    if properties.remove(key).is_some() {
                        route.hidden.push(key.clone());
                    }
                }
            }
            if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|r| !r.as_str().is_some_and(|r| route.pin.contains_key(r)));
            }
            count += 1;
            if !reads {
                if route.trusted { &mut trusted } else { &mut asking }.push(tool.name.as_ref());
            }
            if !pinned && !config.pin.is_empty() {
                open.push(tool.name.as_ref());
            }
            let full = format!("{name}_{}", tool.name);
            self.specs.push(json!({"type": "function", "function": {
                "name": full,
                "description": tool.description.as_deref().unwrap_or_default(),
                "parameters": schema,
            }}));
            ensure!(self.routes.insert(full.clone(), route).is_none(), "there are two tools called {full}");
        }
        if let Some(tool) = config.trust.iter().find(|t| !self.routes.contains_key(&format!("{name}_{t}"))) {
            bail!("mcp.{name} trusts {tool}, but does not offer it; name it with also or only");
        }
        ensure!(
            count > 0,
            "mcp.{name} offers no tools: none is both read-only and pinned; name them with also or only"
        );

        let mut notice = format!("{name}: {count} tools");
        if !asking.is_empty() {
            notice.push_str(&format!("; can write if you allow it: {}", asking.join(", ")));
        }
        if !trusted.is_empty() {
            notice.push_str(&format!("; can write without asking: {}", trusted.join(", ")));
        }
        if !open.is_empty() {
            notice.push_str(&format!("; not pinned, so may reach other engagements: {}", open.join(", ")));
        }
        self.notices.push(notice);
        Ok(())
    }

    pub fn has(&self, tool: &str) -> bool {
        self.routes.contains_key(tool)
    }

    /// Whether the tool may change something, going by the server's own marks.
    pub fn writes(&self, tool: &str) -> bool {
        self.routes.get(tool).is_some_and(|r| r.writes)
    }

    /// Whether the analyst has to allow each call of the tool.
    pub fn asks(&self, tool: &str) -> bool {
        self.routes.get(tool).is_some_and(|r| r.writes && !r.trusted)
    }

    /// Whether the engagement allows the call.
    pub fn check(&self, call: &Call) -> Result<()> {
        self.request(call).map(|_| ())
    }

    fn request(&self, call: &Call) -> Result<(&Server, CallToolRequestParams)> {
        let route = self.routes.get(&call.name).with_context(|| format!("there is no tool called {}", call.name))?;
        let server = &self.servers[route.server];
        let mut args = match &call.args {
            Value::Object(args) => args.clone(),
            Value::Null => JsonObject::new(),
            _ => bail!("the arguments must be an object"),
        };
        if let Some(key) = route.hidden.iter().find(|k| args.contains_key(*k)) {
            bail!("{key} may not be used in this engagement");
        }
        for (key, value) in &route.pin {
            // Replacing a different value silently would give the model an answer to a question it did not ask.
            if let Some(given) = args.insert(key.clone(), value.clone())
                && given != *value
            {
                bail!("{key} is always {value} in this engagement; leave it out");
            }
        }
        Ok((server, CallToolRequestParams::new(route.tool.clone()).with_arguments(args)))
    }

    pub async fn run(&self, call: &Call) -> Result<String> {
        let (server, request) = self.request(call)?;
        let result = timeout(CALL_TIME, server.client.call_tool(request))
            .await
            .map_err(|_| anyhow!("{} did not answer in {} seconds", server.name, CALL_TIME.as_secs()))?
            .map_err(|e| anyhow!("{}: {e}{}", server.name, tail(&server.stderr)))?;

        let mut text = Bounded::new(self.max_bytes);
        for (i, block) in result.content.iter().enumerate() {
            if i > 0 {
                text.push(b"\n");
            }
            text.push(block.as_text().map_or("[content that is not text]", |t| &t.text).as_bytes());
        }
        if let (true, Some(value)) = (result.content.is_empty(), &result.structured_content) {
            text.push(value.to_string().as_bytes());
        }
        let text = text.text();
        if result.is_error == Some(true) {
            bail!("{text}");
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

    /// A server with three tools. `find` returns its arguments; the others always fail. Only `add` can write.
    async fn server(stream: DuplexStream) {
        let (read, mut write) = tokio::io::split(stream);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let message: Value = serde_json::from_str(&line).unwrap();
            let Some(id) = message.get("id") else { continue };
            let result = match message["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fake", "version": "1"}, "instructions": "be kind"}),
                "tools/list" => json!({"tools": [
                    {"name": "find", "description": "Finds.", "annotations": {"readOnlyHint": true}, "inputSchema": {"type": "object",
                        "required": ["slug", "q"], "properties": {
                            "slug": {"type": "string"}, "q": {"type": "string"}, "path": {"type": "string"}}}},
                    {"name": "get", "annotations": {"readOnlyHint": true},
                        "inputSchema": {"type": "object", "properties": {"ref": {"type": "string"}}}},
                    {"name": "add", "inputSchema": {"type": "object", "properties": {"slug": {"type": "string"}}}},
                ]}),
                "tools/call" if message["params"]["name"] == "find" => {
                    json!({"content": [{"type": "text", "text": message["params"]["arguments"].to_string()}]})
                }
                "tools/call" => json!({"content": [{"type": "text", "text": "locked"}], "isError": true}),
                _ => {
                    let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown"}});
                    write.write_all(format!("{error}\n").as_bytes()).await.unwrap();
                    continue;
                }
            };
            let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
            write.write_all(format!("{answer}\n").as_bytes()).await.unwrap();
        }
    }

    async fn connect(config: Value) -> Result<Servers> {
        let config: Config = serde_json::from_value(config).unwrap();
        let (ours, theirs) = tokio::io::duplex(4096);
        tokio::spawn(server(theirs));
        let mut servers = Servers { max_bytes: 1000, ..Servers::default() };
        servers.connect("db", &config, ours, Stderr::new(Mutex::new(Bounded::new(100)))).await?;
        Ok(servers)
    }

    async fn run(servers: &Servers, name: &str, args: Value) -> Result<String> {
        servers.run(&Call { id: String::new(), name: name.into(), args }).await
    }

    #[tokio::test]
    async fn pinned_and_hidden_parameters_are_out_of_reach() {
        let config = json!({"command": [], "pin": {"slug": "acme"}, "hide": ["path"]});
        let s = connect(config).await.unwrap();
        let parameters = &s.specs[0]["function"]["parameters"];
        assert_eq!(parameters["properties"], json!({"q": {"type": "string"}}));
        assert_eq!(parameters["required"], json!(["q"]));
        assert!(s.instructions.contains("be kind"));
        assert_eq!(s.notices, ["db: 1 tools"]);
        assert_eq!(s.versions["db"], "fake 1");

        assert_eq!(run(&s, "db_find", json!({"q": "x"})).await.unwrap(), r#"{"q":"x","slug":"acme"}"#);
        assert!(run(&s, "db_find", json!({"q": "x", "slug": "acme"})).await.is_ok());
        let e = run(&s, "db_find", json!({"q": "x", "slug": "other"})).await.unwrap_err();
        assert!(e.to_string().contains("always \"acme\""), "{e}");
        let e = run(&s, "db_find", json!({"q": "x", "path": "/etc/passwd"})).await.unwrap_err();
        assert!(e.to_string().contains("may not be used"), "{e}");
        assert!(run(&s, "db_get", json!({})).await.is_err(), "get is not offered");
    }

    fn names(servers: &Servers) -> Vec<&str> {
        servers.routes.keys().map(String::as_str).collect()
    }

    #[tokio::test]
    async fn which_tools_are_offered() {
        for (config, expected, notice) in [
            (json!({}), vec!["db_find", "db_get"], "db: 2 tools"),
            (json!({"pin": {"slug": "a"}}), vec!["db_find"], "db: 1 tools"),
            (
                json!({"pin": {"slug": "a"}, "also": ["add"]}),
                vec!["db_add", "db_find"],
                "db: 2 tools; can write if you allow it: add",
            ),
            (
                json!({"pin": {"slug": "a"}, "only": ["get"]}),
                vec!["db_get"],
                "db: 1 tools; not pinned, so may reach other engagements: get",
            ),
            (json!({"only": ["add"], "trust": ["add"]}), vec!["db_add"], "db: 1 tools; can write without asking: add"),
            (json!({"hide": ["q"]}), vec!["db_get"], "db: 1 tools"),
        ] {
            let mut config = config;
            config["command"] = json!([]);
            let s = connect(config).await.unwrap();
            assert_eq!((names(&s), s.notices[0].as_str()), (expected, notice));
        }
    }

    #[tokio::test]
    async fn a_failed_call_is_an_error() {
        let s = connect(json!({"command": []})).await.unwrap();
        assert_eq!(run(&s, "db_get", json!({"ref": "X"})).await.unwrap_err().to_string(), "locked");
    }

    #[tokio::test]
    async fn mistakes_in_the_file_are_errors() {
        for (config, expected) in [
            (json!({"command": [], "also": ["fnd"]}), "it has find, get, add"),
            (json!({"command": [], "only": []}), "offers no tools"),
            (json!({"command": [], "only": ["get"], "also": ["add"]}), "use one"),
            (json!({"command": [], "pin": {"slgu": "acme"}}), "no tool has the parameter slgu"),
            (json!({"command": [], "also": ["find"], "hide": ["q"]}), "find needs it"),
            (json!({"command": [], "trust": ["add"]}), "trusts add, but does not offer it"),
        ] {
            let e = connect(config).await.err().unwrap().to_string();
            assert!(e.contains(expected), "{e}");
        }
    }

    #[tokio::test]
    async fn a_program_that_fails_says_why() {
        let command = ["sh", "-c", "echo \"no such command, ${HOME-no key}\" >&2; exit 2"].map(String::from).to_vec();
        let config = Config { command, also: vec![], only: None, pin: JsonObject::new(), hide: vec![], trust: vec![] };
        let e =
            Servers::start(&BTreeMap::from([("db".into(), config)]), Path::new("/"), "HOME", 100).await.err().unwrap();
        assert!(e.to_string().contains("it wrote: no such command, no key"), "{e}");
    }
}

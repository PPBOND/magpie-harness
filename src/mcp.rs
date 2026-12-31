//! MCP servers a client attaches to one session. Nothing here outlives that session.
use anyhow::{Context, Result, bail, ensure};
use rmcp::{
    ClientHandler, RoleClient, ServiceExt,
    model::{
        CallToolRequest, CallToolRequestParams, CancelledNotification, CancelledNotificationParam,
        ClientConfig, ClientRequest, Implementation, ProtocolVersion, RequestId,
    },
    service::{NotificationContext, Peer, PeerRequestOptions, RunningService},
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex;

const CONNECT: Duration = Duration::from_secs(30);
const CLOSE: Duration = Duration::from_secs(3);
/// Without progress from the server. Cancelling the turn ends a call at once.
const CALL: Duration = Duration::from_secs(600);
const MAX_SERVERS: usize = 64;
const MAX_RESULT: usize = 100_000;
const MAX_TEXT: usize = 8_000;
/// OpenAI endpoints reject a request with more than 128 tools. Reserve room for the built-ins.
const MAX_OPENAI: usize = 128 - crate::tools::MAX_BUILTINS;

/// Pass only process essentials. A server may also receive explicitly configured variables.
pub fn strip_private_env(child: &mut tokio::process::Command) {
    child.env_clear();
    for name in [
        "PATH",
        "PATHEXT",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
        "PROGRAMDATA",
        "LANG",
        "LC_ALL",
        "TZ",
    ] {
        if let Some(value) = std::env::var_os(name) {
            child.env(name, value);
        }
    }
}

type Client = RunningService<RoleClient, Handler>;

enum Kind {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
    Unsupported(String),
}
struct Spec {
    name: String,
    kind: Kind,
}
#[derive(Default)]
struct Handler {
    stale: AtomicBool,
}
impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            Default::default(),
            Implementation::new("arco-magpie", crate::VERSION),
        )
        // The last version with this handshake, which older servers know to answer.
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
    }
    async fn on_tool_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.stale.store(true, Ordering::Release);
    }
}

struct Live {
    client: Client,
    tools: Vec<rmcp::model::Tool>,
}
enum Slot {
    New,
    Ready(Box<Live>),
    /// The reason, until it was told.
    Failed(Option<String>),
    Closed,
}
struct Server {
    spec: Spec,
    cwd: String,
    slot: Mutex<Slot>,
}

/// One tool as offered to the model.
pub struct Tool {
    peer: Peer<RoleClient>,
    name: String,
    /// `mcp__<server>__<tool>`, the form ACP clients know an MCP call by.
    pub title: String,
    pub read_only: bool,
}
/// What the servers offer for one turn.
#[derive(Default)]
pub struct Toolset {
    definitions: Vec<(bool, V)>,
    tools: HashMap<String, Tool>,
    pub instructions: String,
    /// Servers that could not be used, each told once.
    pub notices: Vec<String>,
}
impl Toolset {
    pub fn get(&self, name: &str) -> Option<&Tool> {
        self.tools.get(name)
    }
    pub fn definitions(&self, mode: &str) -> impl Iterator<Item = V> {
        let all = mode != "read-only";
        self.definitions
            .iter()
            .filter(move |(read_only, _)| all || *read_only)
            .map(|(_, def)| def.clone())
    }
}

pub struct Servers {
    servers: Vec<Arc<Server>>,
    capped: AtomicBool,
}

fn pairs(list: &V) -> Result<Vec<(String, String)>> {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            let name = item["name"].as_str().filter(|n| !n.is_empty());
            Ok((
                name.context("Invalid MCP variable or header")?.into(),
                item["value"].as_str().unwrap_or("").into(),
            ))
        })
        .collect()
}
fn spec(v: &V) -> Result<Spec> {
    let name = v["name"].as_str().unwrap_or("").trim();
    ensure!(
        !name.is_empty() && name.len() <= 200 && !name.contains(char::is_control),
        "Invalid MCP server name"
    );
    let text = |key: &str| {
        v[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .with_context(|| format!("MCP server {name} has no {key}"))
            .map(str::to_owned)
    };
    let kind = match v["type"].as_str().unwrap_or("stdio") {
        "stdio" => Kind::Stdio {
            command: text("command")?,
            args: v["args"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| Ok(a.as_str().context("Invalid MCP argument")?.to_owned()))
                .collect::<Result<_>>()?,
            env: pairs(&v["env"])?,
        },
        "http" => {
            let url = text("url")?;
            ensure!(
                matches!(url::Url::parse(&url)?.scheme(), "http" | "https"),
                "MCP server {name} needs an HTTP address"
            );
            Kind::Http {
                url,
                headers: pairs(&v["headers"])?,
            }
        }
        other => Kind::Unsupported(other.chars().take(40).collect()),
    };
    Ok(Spec {
        name: name.into(),
        kind,
    })
}

impl Spec {
    /// An error in words that hold none of the server's secrets.
    fn scrub(&self, error: &str) -> String {
        let secrets = match &self.kind {
            Kind::Stdio { env, .. } => env.as_slice(),
            Kind::Http { headers, .. } => headers.as_slice(),
            Kind::Unsupported(_) => &[],
        };
        let mut text = error.split_whitespace().collect::<Vec<_>>().join(" ");
        for (_, value) in secrets {
            // A header may show without its scheme, as a bearer token does.
            for part in [value.as_str(), value.rsplit(' ').next().unwrap_or("")] {
                if part.len() >= 6 {
                    text = text.replace(part, "[hidden]");
                }
            }
        }
        if let Kind::Http { url, .. } = &self.kind
            && let Ok(url) = url::Url::parse(url)
            && let Some(query) = url.query()
        {
            text = text.replace(query, "[hidden]");
        }
        text.truncate(text.floor_char_boundary(300));
        text
    }
    async fn connect(&self, cwd: &str) -> Result<Client> {
        let handler = Handler::default();
        match &self.kind {
            Kind::Stdio { command, args, env } => {
                let var = |name: &str| {
                    env.iter()
                        .rev()
                        .find(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v.into())
                        .or_else(|| std::env::var_os(name))
                };
                // Finds npx.cmd and the like, which Windows does not start by their bare name.
                let program = which::which_in(command, var("PATH"), cwd)
                    .with_context(|| format!("Program not found: {command}"))?;
                let mut child = tokio::process::Command::new(program);
                child.args(args).current_dir(cwd);
                strip_private_env(&mut child);
                child.envs(env.iter().map(|(k, v)| (k, v)));
                let mut child =
                    rmcp::transport::child_process::process_wrap::tokio::CommandWrap::from(child);
                {
                    use rmcp::transport::child_process::process_wrap::tokio as wrap;
                    // With the job object rmcp adds, the servers end even if this process is killed.
                    child.wrap(wrap::KillOnDrop);
                    #[cfg(windows)]
                    child.wrap(wrap::CreationFlags(0x0800_0000)); // CREATE_NO_WINDOW
                }
                let (transport, _) = TokioChildProcess::builder(child)
                    .stderr(Stdio::null())
                    .spawn()?;
                Ok(handler.serve(transport).await?)
            }
            Kind::Http { url, headers } => {
                let local = match url::Url::parse(url)?.host() {
                    Some(url::Host::Domain(name)) => name == "localhost",
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    None => false,
                };
                let mut http = reqwest::Client::builder()
                    .tls_backend_native()
                    // A redirect would take the headers, and the credentials in them, elsewhere.
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(Duration::from_secs(10));
                if local {
                    http = http.no_proxy();
                }
                let mut custom = HashMap::new();
                for (name, value) in headers {
                    let mut value = http::HeaderValue::from_str(value)
                        .map_err(|_| anyhow::anyhow!("Invalid header {name}"))?;
                    value.set_sensitive(true);
                    custom.insert(name.parse::<http::HeaderName>()?, value);
                }
                let config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .custom_headers(custom);
                let transport = StreamableHttpClientTransport::with_client(http.build()?, config);
                Ok(handler.serve(transport).await?)
            }
            Kind::Unsupported(kind) => bail!("Transport {kind} is not supported"),
        }
    }
}

impl Server {
    async fn open(&self) -> Result<Live> {
        let work = async {
            let client = self.spec.connect(&self.cwd).await?;
            let tools = if client
                .peer_info()
                .is_some_and(|info| info.capabilities.tools.is_some())
            {
                client.list_all_tools().await?
            } else {
                Vec::new()
            };
            Ok(Live { client, tools })
        };
        tokio::time::timeout(CONNECT, work)
            .await
            .unwrap_or_else(|_| bail!("No answer within {} seconds", CONNECT.as_secs()))
    }
    /// Connects a new server or one that went away, and reads a tool list that changed.
    async fn refresh(&self) {
        let mut slot = self.slot.lock().await;
        if let Slot::Ready(live) = &mut *slot
            && !live.client.is_transport_closed()
        {
            if live.client.service().stale.swap(false, Ordering::AcqRel)
                && let Ok(Ok(tools)) =
                    tokio::time::timeout(CONNECT, live.client.list_all_tools()).await
            {
                live.tools = tools;
            }
            return;
        }
        if matches!(*slot, Slot::Failed(_) | Slot::Closed) {
            return;
        }
        *slot = match self.open().await {
            Ok(live) => Slot::Ready(Box::new(live)),
            Err(error) => Slot::Failed(Some(self.spec.scrub(&format!("{error:#}")))),
        };
    }
    async fn close(&self) {
        let slot = std::mem::replace(&mut *self.slot.lock().await, Slot::Closed);
        if let Slot::Ready(mut live) = slot {
            let _ = live.client.close_with_timeout(CLOSE).await;
        }
    }
}

/// A name every endpoint takes: letters, digits, `_` and `-`, at most 64 of them.
fn offered(server: &str, tool: &str, taken: &HashMap<String, Tool>) -> String {
    let full = format!("mcp__{server}__{tool}");
    let clean: String = full
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .collect();
    if clean.len() <= 64 && !taken.contains_key(&clean) {
        return clean;
    }
    let digest = Sha256::digest(full.as_bytes());
    let tail: String = digest[..5].iter().map(|b| format!("{b:02x}")).collect();
    format!("{}_{tail}", &clean[..clean.len().min(53)])
}
fn excerpt(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

impl Servers {
    /// The servers the client named for a session, none of them started yet.
    pub fn parse(list: &V, cwd: &str) -> Result<Option<Arc<Self>>> {
        let list = list.as_array().map(Vec::as_slice).unwrap_or_default();
        if list.is_empty() {
            return Ok(None);
        }
        ensure!(list.len() <= MAX_SERVERS, "Too many MCP servers");
        let servers = list
            .iter()
            .map(|v| {
                Ok(Arc::new(Server {
                    spec: spec(v)?,
                    cwd: cwd.into(),
                    slot: Mutex::new(Slot::New),
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(Arc::new(Self {
            servers,
            capped: AtomicBool::new(false),
        })))
    }
    /// Connects the servers in tasks of their own, so that nothing has to wait for them and a
    /// cancelled turn does not leave one half connected.
    pub fn refresh(&self) -> Vec<tokio::task::JoinHandle<()>> {
        self.servers
            .iter()
            .cloned()
            .map(|server| tokio::spawn(async move { server.refresh().await }))
            .collect()
    }
    pub async fn toolset(&self, openai: bool) -> Toolset {
        for task in self.refresh() {
            let _ = task.await;
        }
        let mut set = Toolset::default();
        let mut dropped = 0;
        for server in &self.servers {
            let name = &server.spec.name;
            let mut slot = server.slot.lock().await;
            let live = match &mut *slot {
                Slot::Ready(live) => live,
                Slot::Failed(reason) => {
                    if let Some(reason) = reason.take() {
                        set.notices
                            .push(format!("[MCP server {name} is unavailable: {reason}]\n"));
                    }
                    continue;
                }
                Slot::New | Slot::Closed => continue,
            };
            if let Some(info) = live.client.peer_info()
                && let Some(text) = info.instructions.as_deref().map(str::trim)
                && !text.is_empty()
            {
                set.instructions.push_str(&format!(
                    "Instructions of the MCP server {name} for its tools:\n{}\n",
                    excerpt(text, MAX_TEXT)
                ));
            }
            for tool in &live.tools {
                if openai && set.definitions.len() == MAX_OPENAI {
                    dropped += 1;
                    continue;
                }
                let id = offered(name, &tool.name, &set.tools);
                let mut schema = V::Object((*tool.input_schema).clone());
                let fields = schema.as_object_mut().unwrap();
                fields.insert("type".into(), json!("object"));
                // One schema with these at its top makes the endpoint refuse the whole request.
                for key in ["oneOf", "anyOf", "allOf"] {
                    fields.remove(key);
                }
                let read_only = tool
                    .annotations
                    .as_ref()
                    .is_some_and(|a| a.read_only_hint == Some(true));
                set.definitions.push((
                    read_only,
                    json!({"name":id,"description":excerpt(tool.description.as_deref().unwrap_or(""),MAX_TEXT),"input_schema":schema}),
                ));
                let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join("_");
                set.tools.insert(
                    id,
                    Tool {
                        peer: live.client.peer().clone(),
                        name: tool.name.to_string(),
                        title: format!("mcp__{}__{}", words(name), words(&tool.name)),
                        read_only,
                    },
                );
            }
        }
        if dropped > 0 && !self.capped.swap(true, Ordering::Relaxed) {
            set.notices.push(format!(
                "[{dropped} MCP tools left out: this protocol takes at most 128 tools]\n"
            ));
        }
        set
    }
    pub async fn close(&self) {
        let tasks: Vec<_> = self
            .servers
            .iter()
            .cloned()
            .map(|server| tokio::spawn(async move { server.close().await }))
            .collect();
        for task in tasks {
            let _ = task.await;
        }
    }
}

/// Tells the server to stop when the turn is dropped before the answer.
struct Running {
    peer: Peer<RoleClient>,
    id: Option<RequestId>,
}
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let peer = self.peer.clone();
            runtime.spawn(async move {
                let params = CancelledNotificationParam::new(Some(id), Some("Turn stopped".into()));
                let _ = peer
                    .send_notification(CancelledNotification::new(params).into())
                    .await;
            });
        }
    }
}

impl Tool {
    /// A text result or content blocks, and whether the tool says that it failed.
    pub async fn call(&self, input: &V) -> Result<(V, bool)> {
        let args = input.as_object().context("Expected tool arguments")?;
        let params = CallToolRequestParams::new(self.name.clone()).with_arguments(args.clone());
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
        let options = PeerRequestOptions::with_timeout(CALL).reset_timeout_on_progress();
        let handle = self.peer.send_request_with_option(request, options).await?;
        let mut running = Running {
            peer: self.peer.clone(),
            id: Some(handle.id.clone()),
        };
        let answer = handle.await_response().await;
        running.id = None;
        result(&serde_json::to_value(answer?)?)
    }
}

fn result(answer: &V) -> Result<(V, bool)> {
    ensure!(
        answer["resultType"] != "input_required",
        "The tool asks for input, which this harness cannot give"
    );
    let mut content = Vec::new();
    let mut text = String::new();
    let mut text_budget = MAX_RESULT;
    let mut image_budget = crate::images::MAX_ENCODED;
    for block in answer["content"].as_array().into_iter().flatten() {
        let image = match block["type"].as_str() {
            Some("image") => Some((&block["mimeType"], &block["data"])),
            Some("resource")
                if block["resource"]["mimeType"]
                    .as_str()
                    .is_some_and(|mime| mime.starts_with("image/")) =>
            {
                Some((&block["resource"]["mimeType"], &block["resource"]["blob"]))
            }
            _ => None,
        };
        let part = if let Some((mime, data)) = image {
            if let (Some(mime), Some(data)) = (mime.as_str(), data.as_str())
                && data.len() <= image_budget
                && let Ok(block) = crate::images::block(mime, data)
            {
                image_budget -= data.len();
                if !text.trim().is_empty() {
                    content.push(json!({"type":"text","text":text}));
                }
                text.clear();
                content.push(block);
                continue;
            }
            "[Unsupported, invalid, or oversized image omitted]".into()
        } else {
            match block["type"].as_str().unwrap_or("") {
                "text" => block["text"].as_str().unwrap_or("").to_owned(),
                "resource" => match block["resource"]["text"].as_str() {
                    Some(text) => text.to_owned(),
                    None => format!(
                        "[Binary resource omitted: {}]",
                        block["resource"]["uri"].as_str().unwrap_or("")
                    ),
                },
                "resource_link" => format!(
                    "[Resource: {}] {}",
                    block["name"].as_str().unwrap_or(""),
                    block["uri"].as_str().unwrap_or("")
                ),
                kind => format!(
                    "[{kind} omitted: {}]",
                    block["mimeType"].as_str().unwrap_or("unknown type")
                ),
            }
        };
        if text_budget == 0 {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
            text_budget -= 1;
        }
        if part.len() > text_budget {
            text.push_str(&part[..part.floor_char_boundary(text_budget)]);
            text.push_str("\n[text truncated]");
            text_budget = 0;
        } else {
            text.push_str(&part);
            text_budget -= part.len();
        }
    }
    if text.trim().is_empty() && content.is_empty() {
        // An empty result is refused by some endpoints.
        text = match answer.get("structuredContent") {
            Some(value) if !value.is_null() => value.to_string(),
            _ => "(no output)".into(),
        };
        if text.len() > MAX_RESULT {
            text.truncate(text.floor_char_boundary(MAX_RESULT));
            text.push_str("\n[text truncated]");
        }
    }
    let content = if content.is_empty() {
        V::from(text)
    } else {
        if !text.trim().is_empty() {
            content.push(json!({"type":"text","text":text}));
        }
        V::Array(content)
    };
    Ok((content, answer["isError"] == true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fit_every_endpoint() {
        let mut taken = HashMap::new();
        assert_eq!(
            offered("my server", "do.it", &taken),
            "mcp__my_server__do_it"
        );
        let long = offered("s", &"工具".repeat(60), &taken);
        assert!(long.len() <= 64 && long.is_ascii());
        assert_ne!(long, offered("s", &"工具".repeat(61), &taken));
        taken.clear();
    }
    #[test]
    fn errors_hide_credentials() {
        let http = spec(
            &json!({"type":"http","name":"x","url":"https://a.test/mcp?key=abcdef123",
            "headers":[{"name":"Authorization","value":"Bearer token-123456"}]}),
        )
        .unwrap();
        let text = http
            .scrub("failed\n https://a.test/mcp?key=abcdef123 token-123456 Bearer token-123456");
        assert!(
            !text.contains("token-123456") && !text.contains("abcdef123"),
            "{text}"
        );
    }
    #[test]
    fn results_keep_text_and_images() {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
        let (content, failed) = result(
            &json!({"isError":true,"content":[{"type":"text","text":"a"},
            {"type":"image","mimeType":"image/png","data":png}]}),
        )
        .unwrap();
        assert!(failed);
        assert_eq!(content[0]["text"], "a");
        assert_eq!(content[1]["source"]["data"], png);
        let invalid =
            result(&json!({"content":[{"type":"image","mimeType":"image/png","data":"AA=="}]}))
                .unwrap();
        assert!(invalid.0.as_str().unwrap().contains("image omitted"));
        assert_eq!(result(&json!({"content":[]})).unwrap().0, "(no output)");
        let long = json!({"content":[{"type":"text","text":"文".repeat(MAX_RESULT)}]});
        assert!(result(&long).unwrap().0.as_str().unwrap().len() < MAX_RESULT + 100);
        assert!(result(&json!({"resultType":"input_required"})).is_err());
    }
    #[test]
    fn malformed_servers_are_refused() {
        assert!(spec(&json!({"name":"x"})).is_err());
        assert!(spec(&json!({"name":"","command":"a"})).is_err());
        assert!(spec(&json!({"type":"http","name":"x","url":"file:///a"})).is_err());
        assert!(matches!(
            spec(&json!({"type":"sse","name":"x","url":"http://a"}))
                .unwrap()
                .kind,
            Kind::Unsupported(_)
        ));
    }
}

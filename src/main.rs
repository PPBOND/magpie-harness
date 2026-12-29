mod computer;
mod delta;
mod images;
mod mcp;
mod models;
mod openai;
mod search;
mod store;
mod terminal;
mod tools;
mod turn;
mod wire;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as V, json};
use std::{
    collections::{HashMap, HashSet},
    env,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use store::{Session, Store, project};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::{oneshot, watch},
};
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_MODEL: &str = "claude/claude-opus-5-6";
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
struct Approval {
    id: String,
    workspace_edit: bool,
    reply: oneshot::Sender<Grant>,
}
#[derive(Clone, Copy, PartialEq)]
enum Grant {
    Deny,
    Once,
    /// This tool, for as long as the session stays attached.
    Always,
}
struct Active {
    cancel: Option<oneshot::Sender<()>>,
    closing: Vec<V>,
    mode: watch::Sender<String>,
    // The turn runs its tools serially, so only one can wait for input.
    approval: Option<Approval>,
}
impl Active {
    fn retire_approval(&mut self, session: &str, mode: Option<&str>) -> Result<()> {
        if let Some(approval) = self.approval.take() {
            let approved = mode == Some("full-access")
                || (mode == Some("accept-edits") && approval.workspace_edit);
            // Retire the card on the wire before acknowledging the mode change.
            update(
                session,
                json!({"sessionUpdate":"session_info_update","_meta":{
                    "arco.dev/permissionResolution":{"requestId":approval.id,"approved":approved}
                }}),
            )?;
        }
        Ok(())
    }
    fn stop(&mut self, session: &str) -> Result<()> {
        if let Some(tx) = self.cancel.take() {
            let _ = tx.send(());
        }
        self.retire_approval(session, None)
    }
}
struct App {
    ledger: Option<turn::Ledger>,
    store: Arc<Mutex<Store>>,
    gw: wire::Gateway,
    models: Vec<models::Model>,
    effort: String,
    window: u64,
    output_limit: Option<u64>,
    cache: delta::Cache,
    busy: Mutex<HashMap<String, Active>>,
    /// The MCP servers of each attached session that has any.
    mcp: Mutex<HashMap<String, Arc<mcp::Servers>>>,
    /// Tools and exact commands the user always allows, by attached session.
    granted: Mutex<HashMap<String, HashSet<String>>>,
}
impl App {
    /// Puts a session's servers in place of those it had, which end on their own.
    fn attach(&self, id: &str, servers: Option<Arc<mcp::Servers>>) {
        let mut all = self.mcp.lock().unwrap();
        let old = match servers {
            Some(servers) => {
                servers.refresh();
                all.insert(id.into(), servers)
            }
            None => all.remove(id),
        };
        drop(all);
        self.granted.lock().unwrap().remove(id);
        if let Some(old) = old {
            tokio::spawn(async move { old.close().await });
        }
    }
}
fn send(v: V) -> Result<()> {
    let mut line = serde_json::to_vec(&v)?;
    line.push(b'\n');
    let mut out = std::io::stdout().lock();
    out.write_all(&line)?;
    out.flush()?;
    Ok(())
}
fn update(id: &str, event: V) -> Result<()> {
    send(
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":id,"update":event}}),
    )
}
fn reply(id: V, answer: Result<V>) -> Result<()> {
    match answer {
        Ok(result) => send(json!({"jsonrpc":"2.0","id":id,"result":result})),
        Err(e) => {
            send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":e.to_string()}}))
        }
    }
}
fn options(app: &App, model: &str, effort: &str, mode: &str) -> V {
    let mut v = vec![
        json!({"id":"model","name":"Model","category":"model","type":"select","currentValue":model,"options":app.models.iter().map(|x|json!({"value":x.id,"name":x.name})).collect::<Vec<_>>()}),
    ];
    if let Some(info) = app.models.iter().find(|m| m.id == model)
        && !info.levels.is_empty()
    {
        v.push(json!({"id":"effort","name":"Reasoning","category":"thought_level","type":"select","currentValue":info.effort(effort),"options":info.levels.iter().map(|v|json!({"value":v,"name":v})).collect::<Vec<_>>() }))
    }
    v.push(json!({"id":"mode","name":"Permissions","category":"mode","type":"select","currentValue":mode,
        "options":[
            {"value":"read-only","name":"Read Only","description":"Read workspace files. MCP tools must declare read-only access and get approval."},
            {"value":"auto","name":"Ask every time","description":"Read workspace files. Ask before edits, PowerShell, desktop capture or input, and MCP tools."},
            {"value":"accept-edits","name":"Accept edits","description":"Read and edit workspace files. Ask before PowerShell, desktop capture or input, and MCP tools."},
            {"value":"full-access","name":"Full Access","description":"Allow PowerShell, desktop capture and input, and MCP tools without asking. File tools may access other directories."}
        ]}));
    json!({"configOptions":v})
}
fn session_info(app: &App, s: &Session) -> V {
    let mut v = options(app, &s.model, &s.effort, &s.mode);
    v["sessionId"] = json!(s.id);
    v["availableCommands"] = commands();
    v
}
fn commands() -> V {
    json!([
 {"name":"remember","description":"Save one project note","input":{"hint":"note"}},
 {"name":"memory","description":"List project notes"},
 {"name":"forget","description":"Forget one note","input":{"hint":"id"}},
 {"name":"history","description":"Search project history locally","input":{"hint":"query"}},
 {"name":"compact","description":"Checkpoint earlier turns, keeping full history"}])
}
fn command(
    app: &Arc<App>,
    method: &str,
    p: &V,
    attached: &mut HashMap<String, String>,
) -> Result<V> {
    let db = app.store.lock().unwrap();
    let id = p["sessionId"].as_str().unwrap_or("");
    let cwd = || project(p["cwd"].as_str().context("Missing project directory")?);
    match method {
        "initialize" => Ok(
            json!({"protocolVersion":1,"agentInfo":{"name":"arco-magpie","title":"Magpie","version":VERSION},"agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true},"mcpCapabilities":{"http":true,"sse":false},"sessionCapabilities":{"list":{},"resume":{},"options":{},"close":{},"delete":{}}},"authMethods":[]}),
        ),
        "session/options" => Ok(options(app, &app.models[0].id, &app.effort, "auto")),
        "session/list" => {
            let offset = p["cursor"].as_str().unwrap_or("0").parse::<i64>()?;
            ensure!((0..i64::MAX - 51).contains(&offset), "Invalid cursor");
            let filter = p["cwd"].as_str().map(project).transpose()?;
            db.list(filter.as_deref(), offset)
        }
        "session/new" | "session/load" | "session/resume" => {
            let path = cwd()?;
            let servers = mcp::Servers::parse(&p["mcpServers"], &path)?;
            let s = if method == "session/new" {
                db.new_session(&path, &app.models[0].id, &app.effort)?
            } else {
                let _guard = db.lease(id)?;
                let s = db.get(id)?;
                ensure!(s.cwd == path, "Session belongs to another project");
                db.recover(id)?;
                if method == "session/load" {
                    turn::replay(&db, id)?
                }
                s
            };
            app.attach(&s.id, servers);
            attached.insert(s.id.clone(), path);
            Ok(session_info(app, &s))
        }
        "session/close" | "session/delete" => {
            let _guard = db.lease(id)?;
            if method == "session/delete" {
                db.db.execute("DELETE FROM sessions WHERE id=?1", [id])?;
            } else {
                db.db
                    .execute("DELETE FROM sessions WHERE id=?1 AND title IS NULL", [id])?;
            }
            attached.remove(id);
            app.attach(id, None);
            app.cache.lock().unwrap().forget(&id.replace('-', ""));
            Ok(json!({}))
        }
        "session/set_model" | "session/set_config_option" => {
            let running = method == "session/set_config_option"
                && p["configId"] == "mode"
                && app.busy.lock().unwrap().contains_key(id);
            let _guard = if running { None } else { Some(db.lease(id)?) };
            let s = db.get(id)?;
            ensure!(attached.get(id) == Some(&s.cwd), "Load session first");
            let (k, v) = if method == "session/set_model" {
                ("model", &p["modelId"])
            } else {
                (p["configId"].as_str().unwrap_or(""), &p["value"])
            };
            let val = v.as_str().context("Value must be text")?;
            match k {
                "mode" if matches!(val, "read-only" | "auto" | "accept-edits" | "full-access") => db.db.execute(
                    "INSERT INTO permissions(sid,mode) VALUES(?1,?2) ON CONFLICT(sid) DO UPDATE SET mode=excluded.mode",
                    [id, val],
                )?,
                "model" if app.models.iter().any(|m| m.id == val) => db
                    .db
                    .execute("UPDATE sessions SET model=?1 WHERE id=?2", [val, id])?,
                "effort" if app.models.iter().any(|m|m.id==s.model && m.levels.iter().any(|l|l==val)) => db
                    .db
                    .execute("UPDATE sessions SET effort=?1 WHERE id=?2", [val, id])?,
                _ => bail!("Invalid option"),
            };
            if k == "mode" && s.mode != val {
                app.granted.lock().unwrap().remove(id);
                if running && let Some(active) = app.busy.lock().unwrap().get_mut(id) {
                    active.mode.send_replace(val.to_owned());
                    active.retire_approval(id, Some(val))?;
                }
            }
            let s = db.get(id)?;
            Ok(options(app, &s.model, &s.effort, &s.mode))
        }
        _ => bail!("Unsupported method"),
    }
}
fn dispatch(app: &Arc<App>, mut req: V, attached: &mut HashMap<String, String>) -> Result<()> {
    let id = req["id"].take();
    if req.get("method").is_none() {
        if let Some(k) = id.as_str()
            && let Some(approval) = app
                .busy
                .lock()
                .unwrap()
                .values_mut()
                .find_map(|active| active.approval.take_if(|a| a.id == k))
        {
            let x = &req["result"]["outcome"];
            let grant = match x["optionId"].as_str() {
                Some("allow") if x["outcome"] == "selected" => Grant::Once,
                Some("always") if x["outcome"] == "selected" => Grant::Always,
                _ => Grant::Deny,
            };
            let _ = approval.reply.send(grant);
        }
        return Ok(());
    }
    let method = req["method"].as_str().unwrap_or("").to_string();
    let p = req["params"].take();
    let sid = p["sessionId"].as_str().unwrap_or("");
    if method == "session/cancel" {
        if let Some(active) = app.busy.lock().unwrap().get_mut(sid) {
            active.stop(sid)?;
        }
        if !id.is_null() {
            reply(id, Ok(json!({})))?
        }
        return Ok(());
    }
    if method == "session/close"
        && let Some(active) = app.busy.lock().unwrap().get_mut(sid)
    {
        active.stop(sid)?;
        attached.remove(sid);
        if !id.is_null() {
            active.closing.push(id);
        }
        return Ok(());
    }
    if id.is_null() {
        return Ok(());
    }
    if method == "session/prompt" {
        let start = (|| -> Result<_> {
            let db = app.store.lock().unwrap();
            let guard = db.lease(sid)?;
            let s = db.get(sid)?;
            ensure!(
                app.models.iter().any(|m| m.id == s.model),
                "Saved model unavailable. Select a configured model before sending."
            );
            ensure!(
                attached.get(sid) == Some(&s.cwd) && project(&s.cwd)? == s.cwd,
                "Load the original project before sending"
            );
            Ok((guard, s))
        })();
        let (guard, s) = match start {
            Ok(v) => v,
            Err(e) => return reply(id, Err(e)),
        };
        let (tx, rx) = oneshot::channel();
        let mut busy = app.busy.lock().unwrap();
        if busy.len() >= 6 || busy.contains_key(sid) {
            return reply(id, Err(anyhow::anyhow!("Busy; no prompt was sent")));
        }
        let (mode_sender, mode) = watch::channel(s.mode.clone());
        busy.insert(
            s.id.clone(),
            Active {
                cancel: Some(tx),
                closing: vec![],
                mode: mode_sender,
                approval: None,
            },
        );
        drop(busy);
        let app = app.clone();
        let mut p = p;
        tokio::spawn(async move {
            let s = Arc::new(s);
            let result = turn::prompt(&app, &s, p["prompt"].take(), rx, &mode).await;
            let closed = {
                let mut running = app.busy.lock().unwrap();
                let closed = running.remove(&s.id).unwrap().closing;
                if !closed.is_empty() {
                    app.attach(&s.id, None);
                    app.cache.lock().unwrap().forget(&s.id.replace('-', ""));
                }
                drop(guard);
                closed
            };
            let persisted = result.is_ok();
            let _ = reply(id, result.map(|reason| json!({"stopReason":reason})));
            for close in closed {
                let _ = reply(
                    close,
                    if persisted {
                        Ok(json!({}))
                    } else {
                        Err(anyhow::anyhow!(
                            "Turn failed during close. Check session history."
                        ))
                    },
                );
            }
        });
        return Ok(());
    }
    let answer = command(app, &method, &p, attached);
    let opened = match (&answer, method.as_str()) {
        (Ok(v), "session/new" | "session/load" | "session/resume") => {
            v["sessionId"].as_str().map(str::to_owned)
        }
        _ => None,
    };
    reply(id, answer)?;
    // After the answer, since the client learns the id of a new session from it.
    if let Some(sid) = opened {
        update(
            &sid,
            json!({"sessionUpdate":"available_commands_update","availableCommands":commands()}),
        )?;
    }
    Ok(())
}
/// Where all profiles keep their data, none of which the file tools may touch.
fn home() -> Result<PathBuf> {
    if let Some(path) = env::var_os("ARCO_MAGPIE_HOME") {
        return Ok(path.into());
    }
    Ok(PathBuf::from(
        env::var_os("LOCALAPPDATA")
            .or_else(|| env::var_os("HOME"))
            .context("Missing home")?,
    )
    .join("ArcoMagpie"))
}
/// The data of this process: a client that shares the computer with others names its own profile.
fn profile() -> Result<PathBuf> {
    let root = home()?;
    ensure!(root.is_absolute(), "ARCO_MAGPIE_HOME must be absolute");
    let name = env::var("ARCO_MAGPIE_PROFILE").unwrap_or_default();
    if name.is_empty() {
        return Ok(root);
    }
    ensure!(
        name.len() <= 100
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "ARCO_MAGPIE_PROFILE takes letters, digits, - and _"
    );
    Ok(root.join("profiles").join(name))
}
fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("arco-magpie {VERSION}");
        return Ok(());
    }
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!(
            "arco-magpie [acp]  |  --version\nConfiguration: MAGPIE_BASE_URL, MAGPIE_KEY_FILE or MAGPIE_API_KEY, MAGPIE_MODELS, MAGPIE_EFFORT, ARCO_MAGPIE_HOME, ARCO_MAGPIE_PROFILE"
        );
        return Ok(());
    }
    let quota = args == ["--quota"];
    ensure!(
        args.is_empty() || args == ["acp"] || quota,
        "Expected acp, --quota or --help"
    );
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?
        .block_on(serve(quota))
}
// A rejected oversized request normally has its envelope before the large params.
fn envelope_id(buf: &[u8]) -> V {
    let head = &buf[..buf.len().min(4096)];
    for (i, _) in head
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b',')
        .take(12)
    {
        let mut obj = head[..i].to_vec();
        obj.push(b'}');
        if let Ok(mut v) = serde_json::from_slice::<V>(&obj)
            && (v["id"].is_string() || v["id"].is_number())
        {
            return v["id"].take();
        }
    }
    V::Null
}
async fn serve(quota: bool) -> Result<()> {
    let root = profile()?;
    let url =
        env::var("MAGPIE_BASE_URL").context("Set MAGPIE_BASE_URL to your HTTPS gateway origin")?;
    let key = if let Some(path) = env::var_os("MAGPIE_KEY_FILE").filter(|p| !p.is_empty()) {
        let file = PathBuf::from(path);
        ensure!(file.is_absolute(), "Use an absolute key file path");
        std::fs::read_to_string(file).context("Cannot read gateway key file")?
    } else {
        env::var("MAGPIE_API_KEY").unwrap_or_default()
    };
    let key = key.trim().to_owned();
    ensure!(
        key.is_ascii() && !key.contains(char::is_whitespace),
        "Expected a single gateway key"
    );
    let gw = wire::Gateway::new(url, key)?;
    if quota {
        println!("{}", models::quota(&gw).await?);
        return Ok(());
    }
    let effort = env::var("MAGPIE_EFFORT").unwrap_or_else(|_| "high".into());
    ensure!(EFFORTS.contains(&effort.as_str()), "Unknown effort");
    let window = env::var("MAGPIE_CONTEXT_WINDOW")
        .unwrap_or_else(|_| "1000000".into())
        .parse::<u64>()?;
    ensure!(
        (16384..=4000000).contains(&window),
        "Invalid context window"
    );
    let output_limit = env::var("MAGPIE_MAX_TOKENS")
        .ok()
        .map(|s| s.parse::<u64>())
        .transpose()?;
    ensure!(
        output_limit.is_none_or(|n| (1..=1_000_000).contains(&n)),
        "Invalid MAGPIE_MAX_TOKENS"
    );
    let db = Store::open(&root)?;
    db.db.execute(
        "CREATE TABLE IF NOT EXISTS origin(url TEXT PRIMARY KEY)",
        [],
    )?;
    db.db.execute(
        "INSERT INTO origin SELECT ?1 WHERE NOT EXISTS(SELECT 1 FROM origin)",
        [&gw.endpoint],
    )?;
    ensure!(
        db.db
            .query_row("SELECT url FROM origin", [], |r| r.get::<_, String>(0))?
            == gw.endpoint,
        "Use a different ARCO_MAGPIE_HOME or ARCO_MAGPIE_PROFILE for another gateway"
    );
    let models = models::load(&gw, &db).await?;
    let app = Arc::new(App {
        ledger: turn::Ledger::start(),
        store: Arc::new(Mutex::new(db)),
        gw,
        models,
        effort,
        window,
        output_limit,
        cache: Default::default(),
        busy: Default::default(),
        mcp: Default::default(),
        granted: Default::default(),
    });
    let mut reader = BufReader::new(tokio::io::stdin());
    let pool = Arc::downgrade(&app.cache);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let Some(pool) = pool.upgrade() else { break };
            pool.lock().unwrap().expire();
        }
    });
    let mut attached = HashMap::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        const LIMIT: u64 = 32 * 1024 * 1024;
        if (&mut reader)
            .take(LIMIT + 1)
            .read_until(b'\n', &mut buf)
            .await?
            == 0
        {
            break;
        }
        if buf.len() > LIMIT as usize {
            if !buf.ends_with(b"\n") {
                loop {
                    let data = reader.fill_buf().await?;
                    if data.is_empty() {
                        break;
                    }
                    let end = data.iter().position(|b| *b == b'\n');
                    let consumed = end.map_or(data.len(), |i| i + 1);
                    reader.consume(consumed);
                    if end.is_some() {
                        break;
                    }
                }
            }
            reply(
                envelope_id(&buf),
                Err(anyhow::anyhow!("Input exceeds 32 MiB. No request sent.")),
            )?;
            buf = Vec::new();
            continue;
        }
        match serde_json::from_slice(&buf) {
            Ok(v) if matches!(v, V::Object(_)) => dispatch(&app, v, &mut attached)?,
            _ => send(
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Malformed JSON-RPC input"}}),
            )?,
        }
    }
    let servers: Vec<_> = app.mcp.lock().unwrap().drain().map(|(_, s)| s).collect();
    for servers in servers
        .into_iter()
        .map(|s| tokio::spawn(async move { s.close().await }))
        .collect::<Vec<_>>()
    {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(4), servers).await;
    }
    Ok(())
}

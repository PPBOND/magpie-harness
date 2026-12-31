mod computer;
mod delta;
mod history_edit;
mod images;
mod mcp;
mod models;
mod openai;
mod privacy;
mod search;
mod store;
mod terminal;
mod tools;
mod turn;
mod wire;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value as V, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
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
const MAX_INPUT: u64 = 32 * 1024 * 1024;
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
    inference: watch::Sender<(String, String)>,
    // The turn runs its tools serially, so only one can wait for input.
    approval: Option<Approval>,
    pending: VecDeque<FollowUp>,
    pending_bytes: u64,
    injected: Vec<V>,
}
struct FollowUp {
    id: V,
    input: turn::Input,
    bytes: u64,
    steering_call: bool,
}
impl Active {
    // Local commands keep their own semantics. Never send a note or a history query to a model.
    fn steering(&self) -> bool {
        self.pending.front().is_some_and(|next| !next.input.local())
    }
    fn pop(&mut self) -> Option<FollowUp> {
        let next = self.pending.pop_front()?;
        self.pending_bytes -= next.bytes;
        Some(next)
    }
    fn retire_approval(&mut self, session: &str, mode: Option<&str>) -> Result<()> {
        if let Some(approval) = self.approval.take() {
            let approved = mode == Some("full-access")
                || (matches!(mode, Some("accept-edits" | "workspace-access"))
                    && approval.workspace_edit);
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
    directories: Mutex<HashMap<String, Vec<String>>>,
    side_questions: Mutex<HashMap<(String, String), oneshot::Sender<()>>>,
    /// The MCP servers of each attached session that has any.
    mcp: Mutex<HashMap<String, Arc<mcp::Servers>>>,
    /// Tools and exact commands the user always allows, by attached session.
    granted: Mutex<HashMap<String, HashSet<String>>>,
}
impl App {
    fn with_directories(&self, mut s: Session) -> Session {
        if let Some(paths) = self.directories.lock().unwrap().get(&s.id) {
            s.directories.clone_from(paths);
        }
        s
    }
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
        v.push(effort_option(info, effort))
    }
    v.push(json!({"id":"mode","name":"Permissions","category":"mode","type":"select","currentValue":mode,
        "options":[
            {"value":"read-only","name":"Read Only","description":"Read workspace files. MCP tools must declare read-only access and get approval."},
            {"value":"auto","name":"Ask every time","description":"Read workspace files. Ask before edits, PowerShell, desktop capture or input, and MCP tools."},
            {"value":"accept-edits","name":"Accept edits","description":"Read and edit workspace files. Ask before PowerShell, desktop capture or input, and MCP tools."},
            {"value":"workspace-access","name":"Workspace Access","description":"Edit primary project files only. Ask before each PowerShell, desktop or MCP action."},
            {"value":"full-access","name":"Full Access","description":"Allow PowerShell, desktop capture and input, and MCP tools without asking. File tools may access other directories."}
        ]}));
    json!({"configOptions":v})
}
fn effort_option(model: &models::Model, effort: &str) -> V {
    json!({"id":"effort","name":"Reasoning","category":"thought_level","type":"select",
        "currentValue":model.effort(effort),"options":model.levels.iter().map(|level|json!({"value":level,"name":level})).collect::<Vec<_>>()})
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
            json!({"protocolVersion":1,"agentInfo":{"name":"arco-magpie","title":"Magpie","version":VERSION},"agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true,"midTurnInput":true},"mcpCapabilities":{"http":true,"sse":false},"sessionCapabilities":{"list":{},"resume":{},"options":{},"close":{},"delete":{},"fork":{},"additionalDirectories":{},"_meta":{"arco.dev/historyEdit":true,"arco.dev/sideQuestion":true,"arco.dev/contextReport":true,"arco.dev/planLimits":true,"arco.dev/usageHistory":true}}},"authMethods":[],"_meta":{"steering":{"supported":true}}}),
        ),
        "session/options" => {
            let mut response = options(app, &app.models[0].id, &app.effort, "auto");
            let efforts = app
                .models
                .iter()
                .map(|model| {
                    (
                        model.id.clone(),
                        if model.levels.is_empty() {
                            V::Null
                        } else {
                            effort_option(model, &app.effort)
                        },
                    )
                })
                .collect::<serde_json::Map<_, _>>();
            response["_meta"] = json!({"arco.dev/modelEfforts":efforts});
            Ok(response)
        }
        "_magpie/session/context" => {
            let source = db.get(id)?;
            ensure!(cwd()? == source.cwd, "Session belongs to another project");
            let saved =
                db.db
                    .query_row("SELECT body FROM context_report WHERE sid=?1", [id], |r| {
                        r.get::<_, String>(0)
                    });
            match saved {
                Ok(saved) => Ok(serde_json::from_str(&saved)?),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(V::Null),
                Err(error) => Err(error.into()),
            }
        }
        "_magpie/session/editPoint" => {
            let source = db.get(id)?;
            ensure!(cwd()? == source.cwd, "Session belongs to another project");
            db.edit_point(id, &p["ref"], &p["text"], &p["occurrence"])
        }
        "session/fork"
        | "_magpie/session/rollback"
        | "_magpie/session/rewindFiles"
        | "_magpie/session/unstage" => {
            let _lease = db.lease(id)?;
            let source = db.get(id)?;
            let owner = if method == "_magpie/session/rewindFiles" && p["cwd"].is_null() {
                attached.get(id) == Some(&source.cwd)
            } else {
                cwd()? == source.cwd
            };
            ensure!(owner, "Session belongs to another project");
            db.recover(id)?;
            match method {
                "session/fork" => {
                    let servers = mcp::Servers::parse(&p["mcpServers"], &source.cwd)?;
                    let additional = directories(&p["additionalDirectories"], &source.cwd)?;
                    let native = p["turnId"].as_str();
                    let extension = p["_meta"]["jetbrains"]["air"]["fork"]["messageId"].as_str();
                    let until = match (native,extension) {
                        (Some(turn),_) => Some(turn),
                        (None,Some(message)) => Some(message.rsplit_once(":answer:").context("The fork message is no longer present. Reopen the conversation.")?.0),
                        _ => None
                    };
                    let copy = db.fork_session(&source, until)?;
                    app.directories
                        .lock()
                        .unwrap()
                        .insert(copy.id.clone(), additional);
                    app.attach(&copy.id, servers);
                    attached.insert(copy.id.clone(), source.cwd);
                    Ok(session_info(app, &copy))
                }
                "_magpie/session/rollback" => {
                    db.rollback(id, &p["beforeTurnId"], &p["lastSeenUserMessageId"])?;
                    // Acknowledged dictionaries match bytes, not turn IDs. Rollback clears the disk hint.
                    Ok(json!({}))
                }
                "_magpie/session/unstage" => {
                    tools::unstage(&db, &source)?;
                    Ok(json!({}))
                }
                _ => history_edit::rewind(
                    &db,
                    &source,
                    &p["userMessageId"],
                    p["dryRun"] == true,
                    p["stage"] == true,
                ),
            }
        }
        "session/list" => {
            let offset = p["cursor"].as_str().unwrap_or("0").parse::<i64>()?;
            ensure!((0..i64::MAX - 51).contains(&offset), "Invalid cursor");
            let filter = p["cwd"].as_str().map(project).transpose()?;
            db.list(filter.as_deref(), offset)
        }
        "session/new" | "session/load" | "session/resume" => {
            let path = cwd()?;
            let additional = directories(&p["additionalDirectories"], &path)?;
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
            app.directories
                .lock()
                .unwrap()
                .insert(s.id.clone(), additional);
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
            app.directories.lock().unwrap().remove(id);
            app.attach(id, None);
            app.cache.lock().unwrap().forget(&id.replace('-', ""));
            Ok(json!({}))
        }
        "session/set_model" | "session/set_config_option" => {
            let running = app.busy.lock().unwrap().contains_key(id);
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
                "mode" if matches!(val, "read-only" | "auto" | "accept-edits" | "workspace-access" | "full-access") => db.db.execute(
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
            if running
                && k != "mode"
                && let Some(active) = app.busy.lock().unwrap().get(id)
            {
                active.inference.send_if_modified(|selected| {
                    if selected.0 == s.model && selected.1 == s.effort {
                        return false;
                    }
                    *selected = (s.model.clone(), s.effort.clone());
                    true
                });
            }
            Ok(options(app, &s.model, &s.effort, &s.mode))
        }
        _ => bail!("Unsupported method"),
    }
}
fn dispatch(
    app: &Arc<App>,
    mut req: V,
    attached: &mut HashMap<String, String>,
    bytes: u64,
) -> Result<()> {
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
    if method == "_magpie/session/cancelSideQuestion" {
        if let Some(key) = p["requestId"].as_str()
            && let Some(cancel) = app
                .side_questions
                .lock()
                .unwrap()
                .remove(&(sid.into(), key.into()))
        {
            let _ = cancel.send(());
        }
        return Ok(());
    }
    if method == "session/close"
        && let Some(active) = app.busy.lock().unwrap().get_mut(sid)
    {
        active.stop(sid)?;
        attached.remove(sid);
        app.directories.lock().unwrap().remove(sid);
        if !id.is_null() {
            active.closing.push(id);
        }
        return Ok(());
    }
    if id.is_null() {
        return Ok(());
    }
    if method == "_magpie/account/limits" {
        let app = app.clone();
        tokio::spawn(async move {
            let _ = reply(id, models::quota(&app.gw).await);
        });
        return Ok(());
    }
    if method == "_session/steering" {
        let input = match turn::input(&p["prompt"], &p["_meta"]["arco.dev/history"]) {
            Ok(input) => input,
            Err(error) => return reply(id, Err(error)),
        };
        let mut running = app.busy.lock().unwrap();
        let Some(active) = running
            .get_mut(sid)
            .filter(|active| active.cancel.is_some() && attached.contains_key(sid))
        else {
            return reply(id, Ok(json!({"outcome":"promptRequired"})));
        };
        if active.pending.len() >= 32 || active.pending_bytes + bytes > MAX_INPUT {
            return reply(
                id,
                Err(anyhow::anyhow!(
                    "Too much pending input. No prompt was sent."
                )),
            );
        }
        active.pending_bytes += bytes;
        active.pending.push_back(FollowUp {
            id,
            input,
            bytes,
            steering_call: true,
        });
        return Ok(());
    }
    if method == "_magpie/session/sideQuestion" {
        let start = (|| -> Result<_> {
            let key = p["requestId"]
                .as_str()
                .filter(|v| !v.is_empty() && v.len() <= 80)
                .context("Missing side question request ID")?;
            let question = p["question"]
                .as_str()
                .filter(|v| !v.trim().is_empty() && v.len() <= 128 * 1024)
                .context("Invalid side question")?;
            let db = app.store.lock().unwrap();
            let source = db.get(sid)?;
            ensure!(attached.get(sid) == Some(&source.cwd), "Load session first");
            let mut active = app.side_questions.lock().unwrap();
            let key = (sid.to_owned(), key.to_owned());
            ensure!(
                active.len() < 8 && !active.contains_key(&key),
                "Side question limit reached"
            );
            let (tx, rx) = oneshot::channel();
            active.insert(key.clone(), tx);
            Ok((key, source, question.to_owned(), rx))
        })();
        let (key, source, question, rx) = match start {
            Ok(start) => start,
            Err(error) => return reply(id, Err(error)),
        };
        let app = app.clone();
        tokio::spawn(async move {
            let source = Arc::new(source);
            let result = tokio::select! {
                biased;
                _=rx => Err(anyhow::anyhow!("Side question cancelled")),
                answer=turn::side_question(&app, &source, &question) => answer.map(|answer| json!({"answer":answer})),
            };
            app.side_questions.lock().unwrap().remove(&key);
            let _ = reply(id, result);
        });
        return Ok(());
    }
    if method == "session/prompt" {
        let input = match turn::input(&p["prompt"], &p["_meta"]["arco.dev/history"]) {
            Ok(input) => input,
            Err(e) => return reply(id, Err(e)),
        };
        // Only this process's attached session can join its own lease.
        if let Some(active) = app.busy.lock().unwrap().get_mut(sid) {
            if active.cancel.is_none() || !attached.contains_key(sid) {
                return unread(id);
            }
            if active.pending.len() >= 32 || active.pending_bytes + bytes > MAX_INPUT {
                return reply(
                    id,
                    Err(anyhow::anyhow!(
                        "Too much pending input. No prompt was sent."
                    )),
                );
            }
            active.pending_bytes += bytes;
            active.pending.push_back(FollowUp {
                id,
                input,
                bytes,
                steering_call: false,
            });
            return Ok(());
        }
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
            Ok((guard, app.with_directories(s)))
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
        let (inference_sender, inference) = watch::channel((s.model.clone(), s.effort.clone()));
        busy.insert(
            s.id.clone(),
            Active {
                cancel: Some(tx),
                closing: vec![],
                mode: mode_sender,
                inference: inference_sender,
                approval: None,
                pending: VecDeque::new(),
                pending_bytes: 0,
                injected: Vec::new(),
            },
        );
        drop(busy);
        let app = app.clone();
        tokio::spawn(async move {
            let s = Arc::new(s);
            let (mut id, mut input, mut cancel) = (id, input, rx);
            let (active, result, meter) = loop {
                let mut meter = turn::Meter::default();
                let result = turn::prompt(
                    &app,
                    &s,
                    input,
                    &mut cancel,
                    &mode,
                    inference.clone(),
                    &mut meter,
                )
                .await;
                let mut running = app.busy.lock().unwrap();
                let active = running.get_mut(&s.id).unwrap();
                // Every joined request receives a response even if persistence or encoding fails.
                for prompt in active.injected.drain(..) {
                    if prompt.is_null() {
                        continue;
                    }
                    let reason = result.as_ref().copied().unwrap_or("error");
                    let _ = reply(prompt, Ok(json!({"stopReason":reason})));
                }
                // A command or an input that raced the last model response still owns a
                // prompt. Check it under the same lock that retires the session lease.
                if matches!(result, Ok("end_turn"))
                    && active.cancel.is_some()
                    && active
                        .pending
                        .front()
                        .is_some_and(|next| !next.steering_call)
                    && let Some(next) = active.pop()
                {
                    if !id.is_null() {
                        let _ = reply(
                            id,
                            Ok(json!({"stopReason":"end_turn","_meta":{"quota":meter.quota()}})),
                        );
                    }
                    id = next.id;
                    input = next.input;
                    continue;
                }
                let active = running.remove(&s.id).unwrap();
                if !active.closing.is_empty() {
                    app.attach(&s.id, None);
                    app.cache.lock().unwrap().forget(&s.id.replace('-', ""));
                }
                drop(guard);
                break (active, result, meter);
            };
            for next in active.pending {
                if next.steering_call {
                    let _ = reply(next.id, Ok(json!({"outcome":"promptRequired"})));
                } else {
                    let _ = unread(next.id);
                }
            }
            let persisted = result.is_ok();
            if !id.is_null() {
                let _ = reply(
                    id,
                    result
                        .map(|reason| json!({"stopReason":reason,"_meta":{"quota":meter.quota()}})),
                );
            }
            for close in active.closing {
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
        (Ok(v), "session/new" | "session/load" | "session/resume" | "session/fork") => {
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
fn directories(value: &V, primary: &str) -> Result<Vec<String>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let paths = value.as_array().context("Invalid additionalDirectories")?;
    ensure!(paths.len() <= 32, "Too many additional directories");
    let private = home()?.canonicalize()?;
    let mut accepted = Vec::new();
    for value in paths {
        let dir = project(value.as_str().context("Invalid directory")?)?;
        ensure!(
            !PathBuf::from(&dir).canonicalize()?.starts_with(&private),
            "Plugin data is private"
        );
        if dir != primary && !accepted.contains(&dir) {
            accepted.push(dir);
        }
    }
    Ok(accepted)
}

fn unread(id: V) -> Result<()> {
    reply(
        id,
        Ok(json!({"stopReason":"cancelled","_meta":{"arco.dev/unread":true}})),
    )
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
        directories: Default::default(),
        side_questions: Default::default(),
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
        if (&mut reader)
            .take(MAX_INPUT + 1)
            .read_until(b'\n', &mut buf)
            .await?
            == 0
        {
            break;
        }
        if buf.len() > MAX_INPUT as usize {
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
            Ok(v) if matches!(v, V::Object(_)) => {
                dispatch(&app, v, &mut attached, buf.len() as u64)?
            }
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

use crate::{App, Grant, mcp, send, store::Session, update};
use anyhow::{Context, Result, ensure};
use serde_json::{Value as V, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tokio::sync::oneshot;
use uuid::Uuid;

pub fn definitions(mode: &str) -> V {
    let mut tools = json!([
    {"name":"list_files","description":"List a project directory. Use . for its root.","input_schema":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}},
    {"name":"read_file","description":"Read a UTF-8 project file (up to 1 MiB). Optional start is a 1-based line.","input_schema":{"type":"object","properties":{"path":{"type":"string"},"start":{"type":"integer","minimum":1}},"required":["path"]}},
    {"name":"edit_file","description":"Replace one unique exact occurrence of old_text with new_text. Empty old_text creates a new file only.","input_schema":{"type":"object","properties":{"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["path","old_text","new_text"]}}
    ]);
    let definitions = tools.as_array_mut().unwrap();
    if mode == "read-only" {
        definitions.pop();
    } else {
        if mode == "full-access" {
            for tool in &mut *definitions {
                tool["input_schema"]["properties"]["path"]["description"] = json!(
                    "Local absolute path or path relative to the workspace, including other directories."
                );
            }
        }
        if cfg!(windows) {
            definitions.push(json!({"name":"powershell","description":"Run a PowerShell 7 command from the project folder and return its exit status and output.",
                "input_schema":{"type":"object","properties":{"command":{"type":"string","maxLength":10000},"timeout":{"type":"integer","minimum":1,"maximum":1800,"description":"Seconds before stopping the command. Defaults to 300."}},"required":["command"]}}));
        }
    }
    tools
}
fn path(s: &Session, rel: &str) -> Result<PathBuf> {
    use std::path::Component;
    let root = Path::new(&s.cwd);
    let mut absolute;
    let (base, rel) = if s.mode == "full-access" {
        // Normalize parent steps before applying the same component and privacy checks.
        ensure!(!rel.is_empty(), "Missing path");
        absolute = root.join(rel);
        #[cfg(windows)]
        ensure!(
            matches!(absolute.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_))),
            "Use a local drive path"
        );
        let drive = absolute
            .ancestors()
            .last()
            .context("Missing root")?
            .to_owned();
        ensure!(drive.is_absolute(), "Expected absolute path");
        let mut clean = drive.clone();
        for part in absolute.strip_prefix(&drive)?.components() {
            match part {
                Component::Normal(name) => clean.push(name),
                Component::ParentDir => ensure!(clean.pop(), "Above filesystem root"),
                Component::CurDir => (),
                _ => anyhow::bail!("Invalid path"),
            }
        }
        absolute = clean;
        let tail = absolute
            .strip_prefix(&drive)?
            .to_str()
            .context("Invalid path")?;
        (
            drive.canonicalize()?,
            if tail.is_empty() { "." } else { tail },
        )
    } else {
        (root.canonicalize()?, rel)
    };
    ensure!(
        !rel.is_empty() && !rel.contains([':', '\0', '\r', '\n']),
        "Invalid relative path"
    );
    let mut p = base.clone();
    for c in Path::new(rel).components() {
        if c == Component::CurDir {
            continue;
        }
        let Component::Normal(n) = c else {
            anyhow::bail!("Outside workspace")
        };
        let s = n.to_string_lossy().to_ascii_lowercase();
        ensure!(
            !s.ends_with([' ', '.'])
                && !s.starts_with(".env")
                && !matches!(
                    s.as_str(),
                    ".git"
                        | ".git-credentials"
                        | ".netrc"
                        | "_netrc"
                        | ".npmrc"
                        | ".pypirc"
                        | ".docker"
                        | ".kube"
                        | ".azure"
                        | ".gnupg"
                        | "gcloud"
                        | "hosts.yml"
                        | "credentials"
                        | "credentials.json"
                        | "credentials.db"
                        | "credentials.toml"
                        | "id_rsa"
                        | "id_dsa"
                        | "id_ed25519"
                        | "id_ecdsa"
                        | "id_ed25519_sk"
                        | "id_ecdsa_sk"
                        | ".ssh"
                        | ".arco"
                        | ".aws"
                        | ".codex"
                        | ".claude"
                        | ".pi"
                        | ".kettu"
                        | "arcomagpie"
                        | "auth.json"
                        | "service-keys.json"
                )
                && !s.ends_with(".pem")
                && !s.ends_with(".key")
                && !s.ends_with("api-key.txt")
                && !s.contains('~'),
            "Protected path"
        );
        p.push(n);
        if let Ok(meta) = p.symlink_metadata() {
            ensure!(
                !meta.is_symlink() && p.canonicalize()?.starts_with(&base),
                "Link outside allowed path"
            );
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                ensure!(
                    meta.file_attributes() & 0x400 == 0,
                    "Reparse points are not supported"
                );
            }
        }
    }
    let private = crate::home()?.canonicalize()?;
    if p != base {
        let parent = p.parent().context("Missing parent")?.canonicalize()?;
        ensure!(parent.starts_with(&base), "Outside workspace");
        ensure!(!parent.starts_with(&private), "Plugin data is private");
    }
    ensure!(!p.starts_with(&private), "Plugin data is private");
    if let Ok(target) = p.canonicalize() {
        if let Some(key) = std::env::var_os("MAGPIE_KEY_FILE").filter(|p| !p.is_empty()) {
            ensure!(
                target != Path::new(&key).canonicalize()?,
                "Gateway credential is private"
            );
        }
        ensure!(!target.starts_with(&private), "Plugin data is private");
    }
    Ok(p)
}

fn read(p: &Path) -> Result<String> {
    ensure!(p.is_file(), "Regular file required");
    let mut s = String::new();
    File::open(p)?.take(1_048_577).read_to_string(&mut s)?;
    ensure!(s.len() <= 1_048_576, "File too large");
    Ok(s)
}
fn perform(s: &Session, name: &str, input: &V) -> Result<String> {
    let rel = input["path"].as_str().context("Missing path")?;
    let p = path(s, rel)?;
    match name {
        "list_files" => {
            let mut names = fs::read_dir(p)?
                .take(301)
                .map(|x| x.map(|v| v.file_name().to_string_lossy().into_owned()))
                .collect::<std::io::Result<Vec<_>>>()?;
            let truncated = names.len() > 300;
            names.truncate(300);
            names.sort();
            if truncated {
                names.push("[truncated after 300 entries]".into());
            }
            Ok(names.join("\n"))
        }
        "read_file" => {
            let text = read(&p)?;
            let start = input["start"].as_u64().unwrap_or(1).saturating_sub(1) as usize;
            let mut buf = String::new();
            for (i, line) in text.lines().enumerate().skip(start) {
                if buf.len() + line.len() > 32000 || i - start >= 350 {
                    buf.push_str(&format!("[truncated before line {}]", i + 1));
                    break;
                }
                buf.push_str(&format!("{}: {line}\n", i + 1))
            }
            Ok(buf)
        }
        "edit_file" => {
            let old = input["old_text"].as_str().context("Missing old_text")?;
            let new = input["new_text"].as_str().context("Missing new_text")?;
            ensure!(new.len() <= 1_048_576, "Edit too large");
            if old.is_empty() {
                let mut file = File::create_new(&p)?;
                file.write_all(new.as_bytes())?;
                file.sync_all()?;
                return Ok("Created new file.".into());
            }
            let original = read(&p)?;
            // read_file presents lines without their terminators. Keep the file's convention.
            let crlf = original.contains("\r\n")
                && original
                    .match_indices('\n')
                    .all(|(i, _)| i > 0 && original.as_bytes()[i - 1] == b'\r');
            let normalize = |s: &str| {
                let lf = s.replace("\r\n", "\n");
                if crlf { lf.replace('\n', "\r\n") } else { lf }
            };
            let (old, new) = (normalize(old), normalize(new));
            ensure!(
                original
                    .find(&old)
                    .is_some_and(|at| original.rfind(&old) == Some(at)),
                "old_text must match exactly once"
            );
            let perms = p.metadata()?.permissions();
            ensure!(!perms.readonly(), "Read-only file");
            let temp = p.with_file_name(format!(".magpie-{}.tmp", Uuid::new_v4()));
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            let result = (|| -> Result<()> {
                f.set_permissions(perms)?;
                f.write_all(original.replacen(&old, &new, 1).as_bytes())?;
                f.sync_all()?;
                drop(f);
                ensure!(
                    path(s, rel)? == p && read(&p)? == original,
                    "File changed during edit"
                );
                fs::rename(&temp, &p)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(&temp);
            }
            result?;
            Ok("Replaced one occurrence.".into())
        }
        _ => anyhow::bail!("Unknown tool"),
    }
}

async fn ask(app: &App, s: &Session, tool: &V, lasting: &str) -> Result<Grant> {
    let request = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    app.approvals
        .lock()
        .unwrap()
        .insert(request.clone(), (s.id.clone(), tx));
    let options = json!([
        {"optionId":"allow","name":"Allow once","kind":"allow_once"},
        {"optionId":"always","name":lasting,"kind":"allow_always"},
        {"optionId":"deny","name":"Deny","kind":"reject_once"}
    ]);
    send(
        json!({"jsonrpc":"2.0","id":request,"method":"session/request_permission","params":{
  "sessionId":s.id,"toolCall":tool,"options":options}}),
    )?;
    Ok(rx.await.unwrap_or(Grant::Deny))
}
pub async fn run(app: &App, s: &Session, n: i64, block: &V, set: &mcp::Toolset) -> Result<V> {
    let call = block["id"].as_str().context("Tool ID missing")?;
    let name = block["name"].as_str().context("Tool name missing")?;
    let input = &block["input"];
    let external = set.get(name);
    let title = match (external, name) {
        (Some(tool), _) => tool.title.clone(),
        (None, "powershell") => "PowerShell 7".into(),
        (None, _) => format!("{} · {}", name, input["path"].as_str().unwrap_or("")),
    };
    let kind = match (external, name) {
        (Some(tool), _) if tool.read_only => "read",
        (Some(_), _) => "other",
        (None, "edit_file") => "edit",
        (None, "powershell") => "execute",
        _ => "read",
    };
    let mut tool_call =
        json!({"toolCallId":call,"title":title,"kind":kind,"status":"pending","rawInput":input});
    if name == "powershell" {
        tool_call["content"] =
            json!([{"type":"content","content":{"type":"text","text":input["command"]}}]);
    } else if name == "edit_file" || external.is_some() {
        tool_call["content"] = json!([{"type":"content","content":{"type":"text","text":serde_json::to_string_pretty(input)?}}]);
    }
    let mut event = tool_call.clone();
    event["sessionUpdate"] = json!("tool_call");
    update(&s.id, event)?;
    let permission = match (external, s.mode.as_str(), name) {
        (Some(_), "auto" | "accept-edits", _) => {
            Some((name.to_owned(), "Allow this tool for this session"))
        }
        // Read-only MCP annotations are supplied by the server, so the user still decides.
        (Some(tool), "read-only", _) if tool.read_only => {
            Some((name.to_owned(), "Allow this tool for this session"))
        }
        (None, "auto", "edit_file") => {
            Some((name.to_owned(), "Allow workspace edits for this session"))
        }
        (None, "auto" | "accept-edits", "powershell") if cfg!(windows) => {
            input["command"].as_str().map(|text| {
                (
                    format!("powershell:{text}"),
                    "Allow this command for this session",
                )
            })
        }
        _ => None,
    };
    let grant = if let Some((key, lasting)) = &permission {
        let known = app
            .granted
            .lock()
            .unwrap()
            .get(&s.id)
            .is_some_and(|tools| tools.contains(key));
        if known {
            Grant::Once
        } else {
            ask(app, s, &tool_call, lasting).await?
        }
    } else {
        match (external, s.mode.as_str(), name) {
            (Some(_), "full-access", _)
            | (
                None,
                "read-only" | "auto" | "accept-edits" | "full-access",
                "read_file" | "list_files",
            )
            | (None, "accept-edits" | "full-access", "edit_file") => Grant::Once,
            (None, "full-access", "powershell") if cfg!(windows) => Grant::Once,
            _ => Grant::Deny,
        }
    };
    let result = if grant != Grant::Deny {
        tokio::task::yield_now().await;
        // Mode changes take store before busy. Linearize admission with them,
        // but never hold either lock during filesystem work.
        let id = {
            let db = app.store.lock().unwrap();
            let busy = app.busy.lock().unwrap();
            ensure!(
                busy.get(&s.id).is_some_and(|turn| turn.cancel.is_some()),
                "Turn stopped before execution"
            );
            let admitted = db.db.execute(
                "INSERT INTO actions(turn,name,state)
                 SELECT n,?2,'started' FROM turns LEFT JOIN permissions USING(sid)
                 WHERE n=?1 AND sid=?3 AND state='pending' AND coalesce(mode,'auto')=?4",
                rusqlite::params![n, title, s.id, s.mode],
            )?;
            ensure!(admitted == 1, "Tool permission changed before execution");
            if grant == Grant::Always
                && let Some((key, _)) = permission
            {
                app.granted
                    .lock()
                    .unwrap()
                    .entry(s.id.clone())
                    .or_default()
                    .insert(key);
            }
            db.db.last_insert_rowid()
        };
        let res = match external {
            Some(tool) => match tool.call(input).await {
                Ok((text, false)) => Ok(text),
                Ok((text, true)) => Err(anyhow::anyhow!(text)),
                Err(error) => Err(error.context("MCP call failed")),
            },
            None if name == "powershell" => crate::terminal::run(&s.cwd, input).await,
            None => perform(s, name, input),
        };
        let db = app.store.lock().unwrap();
        db.db.execute(
            "UPDATE actions SET state=?1 WHERE id=?2",
            rusqlite::params![if res.is_ok() { "completed" } else { "failed" }, id],
        )?;
        res
    } else {
        Err(anyhow::anyhow!(
            "Permission denied. Do not retry this operation."
        ))
    };
    let failed = result.is_err();
    let text = result.unwrap_or_else(|err| format!("{err:#}"));
    update(
        &s.id,
        json!({"sessionUpdate":"tool_call_update","toolCallId":call,"status":if failed{"failed"}else{"completed"},"content":[{"type":"content","content":{"type":"text","text":text}}]}),
    )?;
    Ok(json!({"type":"tool_result","tool_use_id":call,"is_error":failed,"content":text}))
}

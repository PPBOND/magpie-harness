use crate::{App, Grant, mcp, send, store::Session, update};
use anyhow::{Context, Result, ensure};
use serde_json::{Value as V, json};
use std::{
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions},
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

pub const MAX_BUILTINS: usize = 8;
pub const MAX_FILE_BYTES: usize = 1_048_576;
static FILE_COMMITS: Mutex<()> = Mutex::new(());

pub fn reads_only(name: &str) -> bool {
    matches!(name, "read_file" | "list_files" | "find" | "grep")
}

pub fn definitions(mode: &str) -> V {
    let mut tools = json!([
    {"name":"list_files","description":"List directory entries. Defaults to the project directory.","input_schema":{"type":"object","properties":{"path":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":500}}}},
    {"name":"read_file","description":"Read UTF-8 text or open a PNG, JPEG, GIF, WebP or BMP image. For text, start is a 1-based line and limit is the maximum number of lines.","input_schema":{"type":"object","properties":{"path":{"type":"string"},"start":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1,"maximum":350}},"required":["path"]}},
    {"name":"find","description":"Find paths by glob relative to the search directory. A pattern without a slash matches names at any depth. Respects ignore files.","input_schema":{"type":"object","properties":{"path":{"type":"string"},"pattern":{"type":"string","maxLength":1024},"limit":{"type":"integer","minimum":1,"maximum":1000}},"required":["pattern"]}},
    {"name":"grep","description":"Search UTF-8 text in files or directories by regex or literal. Returns paths and line numbers and respects ignore files.","input_schema":{"type":"object","properties":{"path":{"type":"string"},"pattern":{"type":"string","maxLength":1024},"glob":{"type":"string","maxLength":1024},"literal":{"type":"boolean"},"ignoreCase":{"type":"boolean"},"context":{"type":"integer","minimum":0,"maximum":10},"limit":{"type":"integer","minimum":1,"maximum":1000}},"required":["pattern"]}}
    ]);
    let definitions = tools.as_array_mut().unwrap();
    if mode != "read-only" {
        definitions.push(json!({"name":"edit_file","description":"Apply one or more unique, non-overlapping replacements to the original text in one write. Either supply edits or a single old_text/new_text pair. An empty old_text in a single pair only creates a new file.",
            "input_schema":{"type":"object","properties":{"path":{"type":"string"},"edits":{"type":"array","minItems":1,"maxItems":64,"items":{"type":"object","properties":{"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["old_text","new_text"]}},"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["path"]}}));
        definitions.push(json!({"name":"write_file","description":"Write UTF-8 text to a new or existing file. Creates missing parent directories. Use edit_file for targeted changes.",
            "input_schema":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}));
        if cfg!(windows) {
            definitions.push(json!({"name":"powershell","description":"Run a PowerShell 7 command from the project folder and return its exit status and output.",
                "input_schema":{"type":"object","properties":{"command":{"type":"string","maxLength":10000},"timeout":{"type":"integer","minimum":1,"maximum":1800,"description":"Seconds before stopping the command. Defaults to 300."}},"required":["command"]}}));
            definitions.push(json!({"name":"computer_use","description":"Capture or interact with the primary Windows desktop. Take a screenshot before choosing screen coordinates. Positive scroll ticks move up.",
                "input_schema":{"type":"object","properties":{"action":{"type":"string","enum":["screenshot","move","click","scroll","type","press"]},"x":{"type":"integer"},"y":{"type":"integer"},"button":{"type":"string","enum":["left","right","middle"]},"ticks":{"type":"integer","minimum":-20,"maximum":20},"text":{"type":"string","maxLength":2048},"key":{"type":"string","description":"A key or combination, such as Enter or Ctrl+L"}},"required":["action"]}}));
        }
    }
    if mode == "full-access" {
        for tool in definitions {
            if let Some(path) = tool["input_schema"]["properties"].get_mut("path") {
                path["description"] = json!(
                    "Local absolute path or path relative to the workspace, including other directories."
                );
            }
        }
    }
    tools
}
fn path(s: &Session, mode: &str, rel: &str, allow_missing_parents: bool) -> Result<PathBuf> {
    use std::path::Component;
    let root = Path::new(&s.cwd);
    let mut absolute;
    let (base, rel) = if mode == "full-access" {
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
        let base = root.canonicalize()?;
        ensure!(crate::store::project(&s.cwd)? == s.cwd, "Workspace changed");
        let target = Path::new(rel);
        let rel = if target.is_absolute() {
            let tail = target
                .strip_prefix(root)
                .or_else(|_| target.strip_prefix(&base))
                .context("Outside workspace")?;
            if tail.as_os_str().is_empty() {
                "."
            } else {
                tail.to_str().context("Invalid path")?
            }
        } else {
            rel
        };
        (base, rel)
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
        ensure!(allowed_name(n), "Protected path");
        p.push(n);
        if let Ok(meta) = p.symlink_metadata() {
            ensure!(
                !is_link(&meta) && p.canonicalize()?.starts_with(&base),
                "Link outside allowed path"
            );
        }
    }
    let private = crate::home()?.canonicalize()?;
    if p != base {
        let mut parent = p.parent().context("Missing parent")?;
        let parent = loop {
            match parent.canonicalize() {
                Ok(found) => break found,
                Err(e) if allow_missing_parents && e.kind() == std::io::ErrorKind::NotFound => {
                    parent = parent.parent().context("Missing parent")?;
                }
                Err(e) => return Err(e.into()),
            }
        };
        ensure!(parent.starts_with(&base), "Outside workspace");
        ensure!(!parent.starts_with(&private), "Plugin data is private");
    }
    ensure!(!p.starts_with(&private), "Plugin data is private");
    if let Ok(target) = p.canonicalize() {
        ensure!(
            key_path()?.as_ref() != Some(&target),
            "Gateway credential is private"
        );
        ensure!(!target.starts_with(&private), "Plugin data is private");
    }
    Ok(p)
}

pub fn key_path() -> Result<Option<PathBuf>> {
    std::env::var_os("MAGPIE_KEY_FILE")
        .filter(|path| !path.is_empty())
        .map(|path| Path::new(&path).canonicalize().map_err(Into::into))
        .transpose()
}

pub fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.is_symlink()
}

pub fn allowed_name(name: &OsStr) -> bool {
    let s = name.to_string_lossy().to_ascii_lowercase();
    #[cfg(windows)]
    {
        let stem = s.split('.').next().unwrap().trim_end();
        if matches!(stem, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$")
            || stem
                .strip_prefix("com")
                .or_else(|| stem.strip_prefix("lpt"))
                .is_some_and(|n| {
                    matches!(
                        n,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
        {
            return false;
        }
    }
    !s.contains([':', '\0', '\r', '\n'])
        && !s.ends_with([' ', '.'])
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
        && !s.contains('~')
}

pub fn open_file(p: &Path) -> Result<File> {
    ensure!(p.is_file(), "Regular file required");
    let file = File::open(p)?;
    // Canonical paths cannot identify hard links to private files.
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        ensure!(info.nNumberOfLinks == 1, "Hard links are not supported");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            file.metadata()?.nlink() == 1,
            "Hard links are not supported"
        );
    }
    Ok(file)
}

pub fn read(p: &Path) -> Result<String> {
    read_text(open_file(p)?)
}

fn read_text(file: impl Read) -> Result<String> {
    let mut s = String::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_string(&mut s)?;
    ensure!(s.len() <= MAX_FILE_BYTES, "File too large");
    ensure!(!s.contains('\0'), "Binary file");
    Ok(s)
}
pub fn count(input: &V, field: &str, fallback: usize, min: usize, max: usize) -> Result<usize> {
    input.get(field).map_or(Ok(fallback), |value| {
        value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (min..=max).contains(n))
            .with_context(|| format!("{field} must be between {min} and {max}"))
    })
}

fn create_file(p: &Path, text: &str) -> Result<String> {
    let _commit = FILE_COMMITS.lock().unwrap();
    let mut file = File::create_new(p)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok("Created new file.".into())
}

fn replace_file(
    s: &Session,
    mode: &str,
    rel: &str,
    p: &Path,
    original: &str,
    replacement: &str,
) -> Result<()> {
    let perms = p.metadata()?.permissions();
    ensure!(!perms.readonly(), "Read-only file");
    let temp = p.with_file_name(format!(".magpie-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        file.set_permissions(perms)?;
        file.write_all(replacement.as_bytes())?;
        file.sync_all()?;
        drop(file);
        // Other sessions can prepare edits concurrently. Validate again while committing.
        let _commit = FILE_COMMITS.lock().unwrap();
        ensure!(
            path(s, mode, rel, false)? == p && read(p)? == original,
            "File changed during edit"
        );
        fs::rename(&temp, p)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn edit(s: &Session, mode: &str, rel: &str, p: &Path, input: &V) -> Result<String> {
    let edits = if let Some(edits) = input.get("edits") {
        ensure!(
            input.get("old_text").is_none() && input.get("new_text").is_none(),
            "Use edits or a single replacement"
        );
        let edits = edits.as_array().context("Expected an edits array")?;
        ensure!(
            (1..=64).contains(&edits.len()),
            "Supply between 1 and 64 edits"
        );
        edits.as_slice()
    } else {
        std::slice::from_ref(input)
    };
    let mut replacements = Vec::with_capacity(edits.len());
    let mut new_bytes = 0;
    for edit in edits {
        let old = edit["old_text"].as_str().context("Missing old_text")?;
        let new = edit["new_text"].as_str().context("Missing new_text")?;
        ensure!(!new.contains('\0'), "Binary content");
        new_bytes += new.len();
        ensure!(new_bytes <= MAX_FILE_BYTES, "Edit too large");
        if input.get("edits").is_none() && old.is_empty() {
            return create_file(p, new);
        }
        ensure!(!old.is_empty(), "Batch edits need nonempty old_text");
        replacements.push((old, new));
    }

    let original = read(p)?;
    // read_file presents lines without their terminators. Keep the file's convention.
    let crlf = original.contains("\r\n")
        && original
            .match_indices('\n')
            .all(|(i, _)| i > 0 && original.as_bytes()[i - 1] == b'\r');
    let normalize = |s: &str| {
        let lf = s.replace("\r\n", "\n");
        if crlf { lf.replace('\n', "\r\n") } else { lf }
    };
    let mut patches = Vec::with_capacity(edits.len());
    for (old, new) in replacements {
        let old = normalize(old);
        let at = original
            .find(&old)
            .filter(|at| original.rfind(&old) == Some(*at))
            .context("old_text must match exactly once")?;
        patches.push((at, at + old.len(), normalize(new)));
    }
    patches.sort_unstable_by_key(|patch| patch.0);
    let mut text = String::with_capacity(original.len());
    let mut end = 0;
    for (start, stop, new) in patches {
        ensure!(start >= end, "Edit ranges overlap in the original file");
        text.push_str(&original[end..start]);
        text.push_str(&new);
        end = stop;
    }
    text.push_str(&original[end..]);
    ensure!(text.len() <= MAX_FILE_BYTES, "Edited file too large");
    replace_file(s, mode, rel, p, &original, &text)?;
    Ok(if edits.len() == 1 {
        "Replaced one occurrence.".into()
    } else {
        format!("Applied {} replacements.", edits.len())
    })
}

async fn perform(s: &Session, mode: &str, name: &str, input: &V) -> Result<V> {
    let rel = match (input.get("path"), name) {
        (None, "grep" | "find" | "list_files") => ".",
        (value, _) => value.and_then(V::as_str).context("Missing path")?,
    };
    let p = path(s, mode, rel, name == "write_file")?;
    let result = match name {
        "grep" | "find" => crate::search::run(p, name, input).await,
        "list_files" => {
            let limit = count(input, "limit", 300, 1, 500)?;
            let private = crate::home()?.canonicalize()?;
            let key = key_path()?;
            let mut names = Vec::new();
            for entry in fs::read_dir(p)? {
                let entry = entry?;
                let name = entry.file_name();
                let file = entry.path();
                if !allowed_name(&name)
                    || is_link(&entry.metadata()?)
                    || file.starts_with(&private)
                    || key.as_ref() == Some(&file)
                    || (entry.file_type()?.is_file() && open_file(&file).is_err())
                {
                    continue;
                }
                names.push(name.to_string_lossy().into_owned());
                if names.len() > limit {
                    break;
                }
            }
            let truncated = names.len() > limit;
            names.truncate(limit);
            names.sort();
            if truncated {
                names.push(format!("[truncated after {limit} entries]"));
            }
            Ok(names.join("\n"))
        }
        "read_file" => {
            let mut file = BufReader::new(open_file(&p)?);
            if let Some(image) = crate::images::read_file(&mut file)? {
                return Ok(V::Array(vec![image]));
            }
            let text = read_text(file)?;
            let start = count(input, "start", 1, 1, usize::MAX)? - 1;
            let limit = count(input, "limit", 350, 1, 350)?;
            let mut buf = String::new();
            for (i, line) in text.lines().enumerate().skip(start) {
                if buf.len() + line.len() > 32000 || i - start >= limit {
                    buf.push_str(&format!("[truncated before line {}]", i + 1));
                    break;
                }
                buf.push_str(&format!("{}: {line}\n", i + 1))
            }
            Ok(buf)
        }
        "edit_file" => edit(s, mode, rel, &p, input),
        "write_file" => {
            let content = input["content"].as_str().context("Missing content")?;
            ensure!(!content.contains('\0'), "Binary content");
            ensure!(content.len() <= MAX_FILE_BYTES, "Write too large");
            fs::create_dir_all(p.parent().context("Missing parent")?)?;
            let p = path(s, mode, rel, false)?;
            match p.symlink_metadata() {
                Ok(_) => {
                    let original = read(&p)?;
                    replace_file(s, mode, rel, &p, &original, content)?;
                    Ok("Replaced file contents.".into())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => create_file(&p, content),
                Err(e) => Err(e.into()),
            }
        }
        _ => anyhow::bail!("Unknown tool"),
    };
    result.map(V::from)
}

async fn ask(
    app: &App,
    s: &Session,
    tool: &V,
    lasting: Option<&str>,
    mode: &watch::Receiver<String>,
) -> Result<Option<Grant>> {
    let request = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let mut options = vec![
        json!({"optionId":"allow","name":"Allow once","kind":"allow_once"}),
        json!({"optionId":"deny","name":"Deny","kind":"reject_once"}),
    ];
    if let Some(label) = lasting {
        options.insert(
            1,
            json!({"optionId":"always","name":label,"kind":"allow_always"}),
        );
    }
    {
        // Registration and publication must precede any receipt for this request.
        let mut busy = app.busy.lock().unwrap();
        let active = busy.get_mut(&s.id).context("Turn ended")?;
        if mode.has_changed()? {
            return Ok(None);
        }
        ensure!(active.cancel.is_some(), "Turn stopped before approval");
        send(
            json!({"jsonrpc":"2.0","id":request,"method":"session/request_permission","params":{
            "sessionId":s.id,"toolCall":tool,"options":options}}),
        )?;
        active.approval = Some(crate::Approval {
            id: request,
            workspace_edit: tool["kind"] == "edit",
            reply: tx,
        });
    }
    match rx.await {
        Ok(Grant::Always) if lasting.is_none() => Ok(Some(Grant::Deny)),
        Ok(grant) => Ok(Some(grant)),
        Err(_) if mode.has_changed()? => Ok(None),
        Err(_) => Ok(Some(Grant::Deny)),
    }
}

pub async fn run(
    app: &App,
    s: &Session,
    n: i64,
    block: &V,
    set: &mcp::Toolset,
    mut mode: watch::Receiver<String>,
) -> Result<V> {
    let call = block["id"].as_str().context("Tool ID missing")?;
    let name = block["name"].as_str().context("Tool name missing")?;
    let input = &block["input"];
    let external = set.get(name);
    let title = match (external, name) {
        (Some(tool), _) => tool.title.clone(),
        (None, "powershell") => "PowerShell 7".into(),
        (None, "computer_use") => {
            format!("Computer Use · {}", input["action"].as_str().unwrap_or(""))
        }
        (None, _) => format!("{} · {}", name, input["path"].as_str().unwrap_or("")),
    };
    let kind = match (external, name) {
        (Some(tool), _) if tool.read_only => "read",
        (Some(_), _) => "other",
        (None, "edit_file" | "write_file") => "edit",
        (None, "find" | "grep") => "search",
        (None, "powershell" | "computer_use") => "execute",
        _ => "read",
    };
    let mut tool_call =
        json!({"toolCallId":call,"title":title,"kind":kind,"status":"pending","rawInput":input});
    if name == "powershell" {
        tool_call["content"] =
            json!([{"type":"content","content":{"type":"text","text":input["command"]}}]);
    } else if matches!(name, "edit_file" | "write_file" | "computer_use") || external.is_some() {
        tool_call["content"] = json!([{"type":"content","content":{"type":"text","text":serde_json::to_string_pretty(input)?}}]);
    }
    let mut event = tool_call.clone();
    event["sessionUpdate"] = json!("tool_call");
    update(&s.id, event)?;
    let admission = loop {
        let current = mode.borrow_and_update().clone();
        let permission = match (external, current.as_str(), name) {
            (Some(_), "auto" | "accept-edits", _) => {
                Some((name.to_owned(), Some("Allow this tool for this session")))
            }
            // Read-only MCP annotations are supplied by the server, so the user still decides.
            (Some(tool), "read-only", _) if tool.read_only => Some((name.to_owned(), None)),
            (None, "auto", "edit_file" | "write_file") => Some((
                "edit_file".into(),
                Some("Allow workspace edits for this session"),
            )),
            (None, "auto" | "accept-edits", "powershell") if cfg!(windows) => {
                input["command"].as_str().map(|text| {
                    (
                        format!("powershell:{text}"),
                        Some("Allow this command for this session"),
                    )
                })
            }
            // The same desktop action can target a different window next time.
            (None, "auto" | "accept-edits", "computer_use") if cfg!(windows) => {
                Some((name.into(), None))
            }
            _ => None,
        };
        let grant = if let Some((key, lasting)) = &permission {
            let known = lasting.is_some()
                && app
                    .granted
                    .lock()
                    .unwrap()
                    .get(&s.id)
                    .is_some_and(|tools| tools.contains(key));
            if known {
                Grant::Once
            } else {
                match ask(app, s, &tool_call, *lasting, &mode).await? {
                    Some(Grant::Deny) => break None,
                    Some(grant) => grant,
                    None => continue,
                }
            }
        } else {
            match (external, current.as_str(), name) {
                (Some(_), "full-access", _)
                | (None, "accept-edits" | "full-access", "edit_file" | "write_file") => Grant::Once,
                (None, "read-only" | "auto" | "accept-edits" | "full-access", name)
                    if reads_only(name) =>
                {
                    Grant::Once
                }
                (None, "full-access", "powershell" | "computer_use") if cfg!(windows) => {
                    Grant::Once
                }
                _ => Grant::Deny,
            }
        };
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
            // Even a switch away and back invalidates an approval from the older mode.
            if mode.has_changed()? {
                continue;
            }
            if grant == Grant::Deny {
                break None;
            }
            let admitted = db.db.execute(
                "INSERT INTO actions(turn,name,state)
                 SELECT n,?2,'started' FROM turns LEFT JOIN permissions USING(sid)
                 WHERE n=?1 AND sid=?3 AND state='pending' AND coalesce(mode,'auto')=?4",
                rusqlite::params![n, title, s.id, current],
            )?;
            ensure!(admitted == 1, "Tool permission changed before execution");
            if grant == Grant::Always
                && let Some((key, Some(_))) = permission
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
        break Some((id, current));
    };
    let result = if let Some((id, current)) = admission {
        let res = match external {
            Some(tool) => tool.call(input).await.context("MCP call failed"),
            None if name == "powershell" => crate::terminal::run(&s.cwd, input)
                .await
                .map(|text| (V::from(text), false)),
            None if name == "computer_use" => crate::computer::run(input)
                .await
                .map(|content| (content, false)),
            None => perform(s, &current, name, input)
                .await
                .map(|content| (content, false)),
        };
        let db = app.store.lock().unwrap();
        db.db.execute(
            "UPDATE actions SET state=?1 WHERE id=?2",
            rusqlite::params![
                if matches!(&res, Ok((_, false))) {
                    "completed"
                } else {
                    "failed"
                },
                id
            ],
        )?;
        res
    } else {
        Err(anyhow::anyhow!(
            "Permission denied. Do not retry this operation."
        ))
    };
    let (content, failed) = result.unwrap_or_else(|err| (V::from(format!("{err:#}")), true));
    update(
        &s.id,
        json!({"sessionUpdate":"tool_call_update","toolCallId":call,"status":if failed{"failed"}else{"completed"},"content":crate::images::tool_content(&content)}),
    )?;
    Ok(json!({"type":"tool_result","tool_use_id":call,"is_error":failed,"content":content}))
}

//! Only completed turns enter future model requests. Checkpoints never delete transcripts.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value as V, json};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

pub struct Store {
    pub db: Connection,
    root: PathBuf,
}
#[derive(Clone)]
pub struct Session {
    pub id: String,
    pub cwd: String,
    pub model: String,
    pub effort: String,
    pub mode: String,
    pub directories: Vec<String>,
}
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
pub fn project(s: &str) -> Result<String> {
    let p = Path::new(s);
    ensure!(
        p.is_absolute() && p.is_dir(),
        "Choose an existing project folder"
    );
    let p = p.canonicalize()?;
    let s = p.to_str().context("Project path must be UTF-8")?;
    #[cfg(windows)]
    let s = s
        .strip_prefix(r"\\?\")
        .filter(|x| x.as_bytes().get(1) == Some(&b':'))
        .unwrap_or(s);
    Ok(s.into())
}
impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let mut db = Connection::open(root.join("history.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(4))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
 CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY,cwd TEXT NOT NULL,model TEXT NOT NULL,effort TEXT NOT NULL,title TEXT,updated TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS history ON sessions(updated DESC,id);
 CREATE TABLE IF NOT EXISTS permissions(sid TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,mode TEXT NOT NULL CHECK(mode IN ('read-only','auto','accept-edits','workspace-access','full-access')));
 CREATE TABLE IF NOT EXISTS usage(sid TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,used INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS context_report(sid TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,body TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS turns(n INTEGER PRIMARY KEY AUTOINCREMENT,sid TEXT REFERENCES sessions(id) ON DELETE CASCADE,question TEXT NOT NULL,answer TEXT,state TEXT NOT NULL,stamp TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS timeline ON turns(sid,n);
 CREATE TABLE IF NOT EXISTS turn_ids(n INTEGER PRIMARY KEY REFERENCES turns(n) ON DELETE CASCADE, turn_id TEXT NOT NULL, user_id TEXT NOT NULL, last_user TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS steer_ids(n INTEGER REFERENCES turns(n) ON DELETE CASCADE,batch INTEGER NOT NULL,block INTEGER NOT NULL,user_id TEXT NOT NULL,edit_id INTEGER NOT NULL,PRIMARY KEY(n,batch,block));
 CREATE TABLE IF NOT EXISTS file_edits(id INTEGER PRIMARY KEY, sid TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,n INTEGER NOT NULL,path TEXT NOT NULL,before TEXT,after TEXT NOT NULL,state TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS by_file_turn ON file_edits(sid,n,id);
 CREATE TABLE IF NOT EXISTS rewind_stage(sid TEXT REFERENCES sessions(id) ON DELETE CASCADE,path TEXT,before TEXT,after TEXT NOT NULL,edits TEXT NOT NULL,PRIMARY KEY(sid,path));
 CREATE TABLE IF NOT EXISTS interrupted_output(turn INTEGER PRIMARY KEY REFERENCES turns(n) ON DELETE CASCADE,body TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS prefixes(sid TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,digest BLOB NOT NULL);
 CREATE TABLE IF NOT EXISTS projection(n INTEGER PRIMARY KEY REFERENCES turns(n) ON DELETE CASCADE,body TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS pending_results(turn INTEGER REFERENCES turns(n) ON DELETE CASCADE,idx INTEGER,result TEXT,PRIMARY KEY(turn,idx));
 CREATE TABLE IF NOT EXISTS staged_pairs(turn INTEGER REFERENCES turns(n) ON DELETE CASCADE,idx INTEGER,body TEXT NOT NULL,PRIMARY KEY(turn,idx));
 CREATE VIRTUAL TABLE IF NOT EXISTS texts USING fts5(body,tokenize='trigram');
 CREATE TRIGGER IF NOT EXISTS forget_text AFTER DELETE ON turns BEGIN DELETE FROM texts WHERE rowid=old.n; END;
 CREATE TABLE IF NOT EXISTS hints(sid TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,bytes INTEGER,sha BLOB,stamp INTEGER);
 CREATE TABLE IF NOT EXISTS notes(id INTEGER PRIMARY KEY AUTOINCREMENT,cwd TEXT NOT NULL,body TEXT NOT NULL,UNIQUE(cwd,body));
 CREATE TABLE IF NOT EXISTS checkpoints(sid TEXT REFERENCES sessions(id) ON DELETE CASCADE,upto INTEGER NOT NULL,body TEXT NOT NULL,PRIMARY KEY(sid,upto));
 CREATE TABLE IF NOT EXISTS summary_drafts(sid TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,consumed INTEGER NOT NULL,digest BLOB NOT NULL,body TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS actions(id INTEGER PRIMARY KEY,turn INTEGER REFERENCES turns(n) ON DELETE CASCADE,name TEXT NOT NULL,state TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS by_turn ON actions(turn);")?;
        let schema = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Both 0.9.0 builds stored the same ID for different permissions. Require a
        // fresh selection before allowing unattended tools on any ambiguous former grant.
        if schema.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))? < 2 {
            schema.execute_batch(
                "CREATE TABLE permissions_v2(sid TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                    mode TEXT NOT NULL CHECK(mode IN ('read-only','auto','accept-edits','workspace-access','full-access')));
                 INSERT INTO permissions_v2 SELECT sid, CASE mode WHEN 'full-access' THEN 'workspace-access' ELSE mode END FROM permissions;
                 DROP TABLE permissions;
                 ALTER TABLE permissions_v2 RENAME TO permissions;
                 PRAGMA user_version=2;",
            )?;
        }
        schema.commit()?;
        Ok(Self {
            db,
            root: root.into(),
        })
    }
    pub fn lease(&self, id: &str) -> Result<File> {
        ensure!(Uuid::parse_str(id)?.to_string() == id, "Invalid session id");
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join(format!("{id}.lock")))?;
        lock.try_lock().context("Session busy in another client")?;
        Ok(lock)
    }
    pub fn new_session(&self, cwd: &str, model: &str, effort: &str) -> Result<Session> {
        let id = Uuid::new_v4().to_string();
        self.db.execute(
            "INSERT INTO sessions VALUES(?1,?2,?3,?4,NULL,?5)",
            params![id, cwd, model, effort, now()],
        )?;
        self.get(&id)
    }
    pub fn get(&self, id: &str) -> Result<Session> {
        Ok(self.db.query_row(
            "SELECT id,cwd,model,effort,coalesce(mode,'auto') FROM sessions LEFT JOIN permissions ON sid=id WHERE id=?1",
            [id],
            |r| {
                Ok(Session {
                    id: r.get(0)?,
                    cwd: r.get(1)?,
                    model: r.get(2)?,
                    effort: r.get(3)?,
                    mode: r.get(4)?,
                    directories: Vec::new(),
                })
            },
        )?)
    }
    pub fn list(&self, cwd: Option<&str>, offset: i64) -> Result<V> {
        let mut q=self.db.prepare("SELECT id,cwd,title,updated FROM sessions WHERE title IS NOT NULL AND (?1 IS NULL OR cwd=?1) ORDER BY updated DESC,id LIMIT 51 OFFSET ?2")?;
        let mut rows=q.query_map(params![cwd,offset],|r|Ok(json!({"sessionId":r.get::<_,String>(0)?,"cwd":r.get::<_,String>(1)?,"title":r.get::<_,String>(2)?,"updatedAt":r.get::<_,String>(3)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut v = json!({});
        if rows.len() > 50 {
            rows.pop();
            v["nextCursor"] = json!((offset + 50).to_string());
        }
        v["sessions"] = V::Array(rows);
        Ok(v)
    }
    pub fn begin(&self, id: &str, q: &V, title: &str, ids: Option<(&str, &str)>) -> Result<i64> {
        let tx = self.db.unchecked_transaction()?;
        let staged: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM rewind_stage WHERE sid=?1)",
            [id],
            |row| row.get(0),
        )?;
        ensure!(
            !staged,
            "Apply or undo the prepared history edit before sending another prompt"
        );
        tx.execute(
            "UPDATE sessions SET title=coalesce(title,?2),updated=?3 WHERE id=?1",
            params![id, title, now()],
        )?;
        tx.execute(
            "INSERT INTO turns(sid,question,state,stamp) VALUES(?1,?2,'pending',?3)",
            params![id, q.to_string(), now()],
        )?;
        let n = tx.last_insert_rowid();
        if let Some((turn, user)) = ids {
            // A late continuation may start a new native row after the logical turn ended.
            tx.execute(
                "INSERT INTO turn_ids SELECT ?1,?2,?3,?3 WHERE NOT EXISTS (
                    SELECT 1 FROM turn_ids JOIN turns USING(n) WHERE sid=?4 AND (turn_id=?2 OR user_id=?3))",
                params![n, turn, user, id],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }
    pub fn turn_id(&self, n: i64) -> Result<String> {
        Ok(self.db.query_row("SELECT coalesce(turn_id,'magpie:'||n) FROM turns LEFT JOIN turn_ids USING(n) WHERE n=?1",[n],|row|row.get(0))?)
    }
    pub fn record_steering(
        &self,
        n: i64,
        batch: usize,
        boundaries: &[(usize, String)],
    ) -> Result<()> {
        if boundaries.is_empty() {
            return Ok(());
        }
        let tx = self.db.unchecked_transaction()?;
        for (block, user) in boundaries {
            tx.execute(
                "INSERT INTO steer_ids SELECT ?1,?2,?3,?4,coalesce(max(id),0) FROM file_edits",
                params![n, i64::try_from(batch)?, i64::try_from(*block)?, user],
            )?;
        }
        tx.execute(
            "UPDATE turn_ids SET last_user=?2 WHERE n=?1",
            params![n, boundaries.last().unwrap().1],
        )?;
        tx.commit()?;
        Ok(())
    }
    // Keep the unresolved batch durable before the first effect. A crash must not
    // turn a missing response into permission to repeat the operation.
    pub fn stage(&self, n: i64, answer: &[V]) -> Result<()> {
        ensure!(
            answer.len() >= 2 && answer.len().is_multiple_of(2),
            "Invalid tool batch"
        );
        let split = answer.len() - 2;
        let tx = self.db.unchecked_transaction()?;
        // Archive just the preceding complete pair. The pending tail and
        // its overlay are replaced in the same transaction as the archive.
        if split > 0 {
            tx.execute(
                "INSERT INTO staged_pairs VALUES(?1,?2,?3)",
                params![
                    n,
                    i64::try_from(split / 2 - 1)?,
                    serde_json::to_string(&answer[split - 2..split])?
                ],
            )?;
        }
        Self::write_tail(&tx, n, &answer[split..])?;
        tx.commit()?;
        Ok(())
    }
    // Steering updates the already staged batch without archiving the previous pair twice.
    pub fn replace_tail(&self, n: i64, pair: &[V]) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        Self::write_tail(&tx, n, pair)?;
        tx.commit()?;
        Ok(())
    }
    fn write_tail(tx: &rusqlite::Transaction<'_>, n: i64, pair: &[V]) -> Result<()> {
        tx.execute("DELETE FROM pending_results WHERE turn=?", [n])?;
        ensure!(
            tx.execute(
                "UPDATE turns SET answer=?1 WHERE n=?2 AND state='pending'",
                params![serde_json::to_string(pair)?, n]
            )? == 1,
            "Stale batch"
        );
        Ok(())
    }
    pub fn finish(
        &self,
        n: i64,
        state: &str,
        answer: &[V],
        prompt: &str,
        usage: u64,
        interrupted: &str,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute("DELETE FROM pending_results WHERE turn=?", [n])?;
        tx.execute("DELETE FROM staged_pairs WHERE turn=?", [n])?;
        // Only replay shows this fragment. It must never enter prompts, summaries or cache hints.
        if !interrupted.is_empty() {
            tx.execute(
                "INSERT INTO interrupted_output VALUES(?1,?2)",
                params![n, interrupted],
            )?;
        }
        ensure!(
            tx.execute(
                "UPDATE turns SET answer=?1,state=?2 WHERE n=?3 AND state='pending'",
                params![serde_json::to_string(answer)?, state, n]
            )? == 1,
            "Stale turn"
        );
        if matches!(state, "ok" | "partial") && usage > 0 {
            tx.execute(
                "INSERT OR REPLACE INTO usage SELECT sid,?1 FROM turns WHERE n=?2",
                params![i64::try_from(usage)?, n],
            )?;
        }
        if matches!(state, "ok" | "partial") {
            let mut visible = String::from(prompt);
            for block in answer
                .iter()
                .filter_map(|m| m["content"].as_array())
                .flatten()
            {
                if block["type"] == "text"
                    && let Some(v) = block["text"].as_str()
                {
                    visible.push('\n');
                    visible.push_str(v)
                }
            }
            tx.execute(
                "INSERT INTO texts(rowid,body) VALUES(?1,?2)",
                params![n, visible],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn recover(&self, id: &str) -> Result<()> {
        let mut pending = self.db.prepare(
            "SELECT n,answer FROM turns WHERE sid=? AND state='pending' AND answer IS NOT NULL",
        )?;
        let batches = pending
            .query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (n, raw) in batches {
            let mut answer = Vec::new();
            let mut pairs = self
                .db
                .prepare("SELECT idx,body FROM staged_pairs WHERE turn=? ORDER BY idx")?;
            let mut saved = pairs.query([n])?;
            while let Some(row) = saved.next()? {
                ensure!(
                    row.get::<_, i64>(0)? == i64::try_from(answer.len() / 2)?,
                    "Incomplete tool history"
                );
                let pair: [V; 2] = serde_json::from_slice(row.get_ref(1)?.as_bytes()?)?;
                answer.extend(pair);
            }
            drop(saved);
            answer.extend(serde_json::from_str::<Vec<V>>(&raw)?);
            let results = answer.last_mut().context("Empty tool batch")?["content"]
                .as_array_mut()
                .context("Missing results")?;
            let mut query = self
                .db
                .prepare("SELECT idx,result FROM pending_results WHERE turn=?")?;
            let mut rows = query.query([n])?;
            while let Some(r) = rows.next()? {
                let slot = results
                    .get_mut(usize::try_from(r.get::<_, i64>(0)?)?)
                    .context("Unknown result")?;
                *slot = serde_json::from_str(&r.get::<_, String>(1)?)?;
            }
            drop(rows);
            Self::interruption(&mut answer, "interrupted");
            self.finish(n, "partial", &answer, "", 0, "")?;
        }
        self.db.execute(
            "UPDATE turns SET state='interrupted' WHERE sid=?1 AND state='pending'",
            [id],
        )?;
        Ok(())
    }
    pub fn interruption(answer: &mut Vec<V>, status: &str) {
        answer.push(json!({"role":"assistant","content":[{"type":"text","text":format!("[{status}] Interrupted turn. Verify any uncertain tool effects before continuing. No automatic retry.")}]}));
    }
    pub fn checkpoint(&self, id: &str) -> Result<(i64, String)> {
        Ok(self
            .db
            .query_row(
                "SELECT upto,body FROM checkpoints WHERE sid=?1 ORDER BY upto DESC LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default())
    }
    // Signed reasoning is only reusable under the exact same prefix. Preserve
    // original transcripts and materialize the changed wire projection once.
    pub fn prepare_prefix(&self, id: &str, cut: i64, header: &[u8], path: &str) -> Result<()> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::new()
            .chain_update(path)
            .chain_update(cut.to_le_bytes())
            .chain_update(header)
            .finalize();
        let tx = self.db.unchecked_transaction()?;
        if tx.execute("INSERT INTO prefixes VALUES(?1,?2) ON CONFLICT(sid) DO UPDATE SET digest=excluded.digest WHERE digest<>excluded.digest",params![id,&digest[..]])?==0 {
            return Ok(());
        }
        {
            let mut q=tx.prepare("SELECT n,answer FROM turns WHERE sid=?1 AND n>?2 AND state IN ('ok','partial') AND instr(answer,'thinking')>0 AND NOT EXISTS (SELECT 1 FROM projection p WHERE p.n=turns.n)")?;
            let mut rows = q.query(params![id, cut])?;
            while let Some(row) = rows.next()? {
                let mut messages: Vec<V> = serde_json::from_slice(row.get_ref(1)?.as_bytes()?)?;
                for msg in &mut messages {
                    if msg["role"] == "assistant" {
                        let blocks = msg["content"]
                            .as_array_mut()
                            .context("Missing assistant content")?;
                        blocks.retain(|b| {
                            !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking"))
                        });
                    }
                }
                tx.execute(
                    "INSERT INTO projection VALUES(?1,?2)",
                    params![row.get::<_, i64>(0)?, serde_json::to_string(&messages)?],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    // Columns are serialized by this process. Keep complete turns intact, including tool pairs.
    pub fn append_history(&self, id: &str, cut: i64, buf: &mut Vec<u8>) -> Result<()> {
        let mut q = self.db.prepare(
            "SELECT question,coalesce(body,answer) FROM turns LEFT JOIN projection USING(n) WHERE sid=?1 AND n>?2 AND state IN ('ok','partial') ORDER BY n",
        )?;
        let mut rows = q.query(params![id, cut])?;
        while let Some(row) = rows.next()? {
            let question = row.get_ref(0)?.as_bytes()?;
            let answer = row.get_ref(1)?.as_bytes()?;
            ensure!(
                answer.starts_with(b"[") && answer.ends_with(b"]") && answer.len() > 2,
                "Invalid history"
            );
            // Leave space for the next prompt after a large image result.
            buf.reserve(question.len() + answer.len() + 4096);
            buf.extend_from_slice(question);
            buf.push(b',');
            buf.extend_from_slice(&answer[1..answer.len() - 1]);
            buf.push(b',');
        }
        Ok(())
    }
    pub fn hint(&self, id: &str) -> Result<Option<(usize, [u8; 32])>> {
        Ok(self
            .db
            .query_row(
                "SELECT bytes,sha FROM hints WHERE sid=?1 AND typeof(stamp)='integer'
             AND unixepoch()-stamp BETWEEN 0 AND ?2 AND typeof(bytes)='integer'
             AND bytes BETWEEN 16384 AND ?3 AND typeof(sha)='blob' AND length(sha)=32",
                params![
                    id,
                    crate::delta::DICT_TTL.as_secs() as i64 - 1,
                    crate::delta::MAX as i64
                ],
                |r| Ok((r.get::<_, u32>(0)? as usize, r.get(1)?)),
            )
            .optional()?)
    }
    pub fn retire_hint(&self, id: &str, sum: &[u8; 32]) {
        if self
            .db
            .execute(
                "DELETE FROM hints WHERE sid=?1 AND sha=?2",
                params![id, &sum[..]],
            )
            .is_err()
        {
            eprintln!("Could not retire stale upload hint");
        }
    }
    pub fn turns(&self, id: &str, after: i64, until: i64) -> Result<Vec<(i64, Vec<V>)>> {
        let mut q=self.db.prepare("SELECT n,question,answer FROM turns WHERE sid=?1 AND state IN ('ok','partial') AND n>?2 AND n<=?3 ORDER BY n")?;
        let mut result = Vec::new();
        let mut rows = q.query(params![id, after, until])?;
        while let Some(row) = rows.next()? {
            let question: V = serde_json::from_slice(row.get_ref(1)?.as_bytes()?)?;
            let mut turn = vec![question];
            turn.extend(serde_json::from_slice::<Vec<V>>(
                row.get_ref(2)?.as_bytes()?,
            )?);
            result.push((row.get(0)?, turn));
        }
        Ok(result)
    }
    pub fn remember(&self, cwd: &str, body: &str) -> Result<i64> {
        ensure!(
            !body.is_empty() && body.chars().count() <= 1000,
            "Note must be 1–1000 characters"
        );
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO notes(cwd,body) VALUES(?1,?2)",
            [cwd, body],
        )?;
        let count: i64 = tx.query_row(
            "SELECT sum(length(body)+1) FROM notes WHERE cwd=?1",
            [cwd],
            |r| r.get(0),
        )?;
        ensure!(
            count <= 6000,
            "Memory is full. Review /memory and /forget before adding notes."
        );
        let n = tx.query_row(
            "SELECT id FROM notes WHERE cwd=?1 AND body=?2",
            [cwd, body],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(n)
    }
    pub fn notes(&self, cwd: &str) -> Result<String> {
        let mut s = self
            .db
            .prepare("SELECT id,body FROM notes WHERE cwd=?1 ORDER BY id")?;
        Ok(s.query_map([cwd], |r| {
            Ok(format!(
                "{} · {}",
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .join("\n"))
    }
    pub fn search(&self, cwd: &str, query: &str) -> Result<String> {
        ensure!(!query.is_empty(), "Use /history <text>");
        let (predicate, excerpt, needle) = if query.chars().count() >= 3 {
            (
                "texts MATCH ?2",
                "snippet(texts,0,'[',']','…',48)",
                format!("\"{}\"", query.replace('"', "\"\"")),
            )
        } else {
            (
                "instr(lower(texts.body),lower(?2))>0",
                "substr(texts.body,max(1,instr(lower(texts.body),lower(?2))-30),96)",
                query.to_owned(),
            )
        };
        let mut q=self.db.prepare(&format!("SELECT s.title,t.stamp,t.n,{excerpt} FROM texts JOIN turns t ON t.n=texts.rowid JOIN sessions s ON t.sid=s.id WHERE s.cwd=?1 AND {predicate} ORDER BY t.n DESC LIMIT 12"))?;
        let hits = q
            .query_map([cwd, needle.as_str()], |r| {
                Ok(format!(
                    "#{} · {} · {}\n> {}",
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(3)?.replace(['\r', '\n'], " ")
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(if hits.is_empty() {
            "No matches.".into()
        } else {
            hits.join("\n")
        })
    }
}

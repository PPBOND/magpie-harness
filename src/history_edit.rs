use crate::store::{Session, Store, now};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use uuid::Uuid;

// The row number fallback gives existing conversations stable checkpoints.
const TURN: &str = "coalesce(turn_id, 'magpie:' || n)";
const USER: &str = "coalesce(user_id, 'magpie:' || n || ':user')";
const LAST: &str = "coalesce(last_user, 'magpie:' || n || ':user')";

impl Store {
    pub fn edit_point(
        &self,
        sid: &str,
        reference: &Value,
        text: &Value,
        occurrence: &Value,
    ) -> Result<Value> {
        let selected = if let Some(id) = reference.as_str() {
            self.checkpoint_row(sid, id, USER)?
        } else {
            let text = text
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .context("Missing message reference")?;
            let mut remaining = occurrence
                .as_u64()
                .filter(|at| *at > 0)
                .context("Missing message occurrence")?;
            let mut stmt = self
                .db
                .prepare("SELECT n,question FROM turns WHERE sid=?1 ORDER BY n")?;
            let mut rows = stmt.query([sid])?;
            let mut found = None;
            while let Some(row) = rows.next()? {
                let input: Value = serde_json::from_slice(row.get_ref(1)?.as_bytes()?)?;
                let first = input["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["text"].as_str())
                    .flat_map(str::lines)
                    .map(str::trim)
                    .find(|line| !line.is_empty());
                if first.is_some_and(|line| line.encode_utf16().take(200).eq(text.encode_utf16())) {
                    remaining -= 1;
                    if remaining == 0 {
                        found = Some(row.get::<_, i64>(0)?);
                        break;
                    }
                }
            }
            found.context("The checkpoint is no longer present. Reopen the conversation.")?
        };
        let actual = self.last_user(sid)?;
        self.db.query_row(&format!("SELECT {TURN},{USER} FROM turns LEFT JOIN turn_ids USING(n) WHERE sid=?1 AND n=?2"),params![sid,selected],
            |r| Ok(json!({"turnId":r.get::<_,String>(0)?,"userMessageId":r.get::<_,String>(1)?,"lastSeenUserMessageId":actual}))).map_err(Into::into)
    }

    fn last_user(&self, sid: &str) -> Result<String> {
        self.db.query_row(
            &format!("SELECT {LAST} FROM turns LEFT JOIN turn_ids USING(n) WHERE sid=?1 ORDER BY n DESC LIMIT 1"),
            [sid], |r| r.get(0)
        ).map_err(Into::into)
    }
    fn checkpoint_row(&self, sid: &str, id: &str, column: &str) -> Result<i64> {
        self.db
            .query_row(
                &format!(
                    "SELECT n FROM turns LEFT JOIN turn_ids USING(n) WHERE sid=?1 AND {column}=?2"
                ),
                params![sid, id],
                |r| r.get(0),
            )
            .optional()?
            .context("The checkpoint is no longer present. Reopen the conversation.")
    }

    pub fn fork_session(&self, source: &Session, target: Option<&str>) -> Result<Session> {
        let cutoff = target
            .map(|id| self.checkpoint_row(&source.id, id, TURN))
            .transpose()?
            .unwrap_or(i64::MAX);
        let id = Uuid::new_v4().to_string();
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO sessions SELECT ?1,cwd,model,effort,title,?2 FROM sessions WHERE id=?3",
            params![id, now(), source.id],
        )?;
        tx.execute(
            "INSERT INTO permissions SELECT ?1,mode FROM permissions WHERE sid=?2",
            params![id, source.id],
        )?;
        tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS fork_rows(old INTEGER PRIMARY KEY,new INTEGER); DELETE FROM fork_rows;")?;
        // SQLite allocates the new row IDs; retain source IDs for each copied turn and checkpoint.
        let mut read = tx.prepare(&format!("SELECT n,{TURN},{USER},{LAST} FROM turns LEFT JOIN turn_ids USING(n) WHERE sid=?1 AND n<=?2 ORDER BY n"))?;
        let mut rows = read.query(params![source.id, cutoff])?;
        while let Some(row) = rows.next()? {
            let old: i64 = row.get(0)?;
            tx.execute("INSERT INTO turns(sid,question,answer,state,stamp) SELECT ?1,question,answer,state,stamp FROM turns WHERE n=?2",params![id,old])?;
            let new = tx.last_insert_rowid();
            tx.execute("INSERT INTO fork_rows VALUES(?1,?2)", params![old, new])?;
            tx.execute(
                "INSERT INTO turn_ids VALUES(?1,?2,?3,?4)",
                params![
                    new,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?
                ],
            )?;
        }
        drop(rows);
        drop(read);
        tx.execute_batch("INSERT INTO interrupted_output SELECT new,body FROM interrupted_output JOIN fork_rows ON turn=old;
            INSERT INTO steer_ids SELECT new,batch,block,user_id,edit_id FROM steer_ids JOIN fork_rows ON n=old;
            INSERT INTO actions(turn,name,state) SELECT new,name,state FROM actions JOIN fork_rows ON turn=old;
            INSERT INTO texts(rowid,body) SELECT new,body FROM texts JOIN fork_rows ON texts.rowid=old;")?;
        tx.execute("INSERT INTO checkpoints SELECT ?1,new,body FROM checkpoints JOIN fork_rows ON upto=old WHERE sid=?2",params![id,source.id])?;
        tx.execute_batch("DELETE FROM fork_rows;")?;
        tx.commit()?;
        self.get(&id)
    }

    pub fn rollback(&self, sid: &str, before: &Value, last: &Value) -> Result<()> {
        let before = before.as_str().context("Missing turn checkpoint")?;
        let cutoff = self.checkpoint_row(sid, before, TURN)?;
        let actual = self.last_user(sid)?;
        ensure!(
            last.as_str() == Some(&actual),
            "The conversation changed. Reopen it and try again."
        );
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM turns WHERE sid=?1 AND n>=?2",
            params![sid, cutoff],
        )?;
        tx.execute(
            "DELETE FROM checkpoints WHERE sid=?1 AND upto>=?2",
            params![sid, cutoff],
        )?;
        for table in [
            "usage",
            "prefixes",
            "hints",
            "summary_drafts",
            "context_report",
        ] {
            tx.execute(&format!("DELETE FROM {table} WHERE sid=?1"), [sid])?;
        }
        tx.execute(
            "UPDATE sessions SET updated=?2 WHERE id=?1",
            params![sid, now()],
        )?;
        tx.execute("DELETE FROM rewind_stage WHERE sid=?1", [sid])?;
        tx.commit()?;
        Ok(())
    }
}

pub fn rewind(db: &Store, s: &Session, user: &Value, dry: bool, stage: bool) -> Result<Value> {
    let user = user.as_str().context("Missing message checkpoint")?;
    let steered: Option<(i64, i64)> = db
        .db
        .query_row(
            "SELECT n,edit_id FROM steer_ids JOIN turns USING(n) WHERE sid=?1 AND user_id=?2",
            params![s.id, user],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (cutoff, after) = match steered {
        Some(cutoff) => cutoff,
        None => (db.checkpoint_row(&s.id, user, USER)?, 0),
    };
    crate::tools::rewind(db, s, cutoff, after, dry, stage)
        .map(|files| {
            json!({
                "canRewind": true, "dryRun":dry, "filesChanged":files, "error":null,
                "insertions":null, "deletions":null, "skippedLinks":0
            })
        })
        .or_else(|error| {
            if stage {
                crate::tools::unstage(db, s).context("Could not put back the staged files")?;
            }
            Ok(json!({
                "canRewind": false, "dryRun":dry, "filesChanged":[], "error":error.to_string(),
                "insertions":null, "deletions":null, "skippedLinks":0
            }))
        })
}

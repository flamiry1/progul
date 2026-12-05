use crate::error::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, sync::Mutex};
use uuid::Uuid;

pub struct Store {
    connection: Mutex<Connection>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Draft {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub body: Value,
    pub revision: i64,
    pub updated: String,
}

#[derive(Deserialize)]
pub struct DraftInput {
    pub kind: String,
    pub title: String,
    #[serde(default = "empty_object")]
    pub body: Value,
    pub revision: Option<i64>,
}

fn empty_object() -> Value {
    json!({})
}

impl Store {
    pub fn open(file: &Path) -> Result<Self> {
        let connection = Connection::open(file)?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS drafts (
                 id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL,
                 body TEXT NOT NULL, revision INTEGER NOT NULL, updated TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS revisions (
                 draft_id TEXT NOT NULL REFERENCES drafts(id) ON DELETE CASCADE,
                 revision INTEGER NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
                 updated TEXT NOT NULL, PRIMARY KEY (draft_id, revision)
             );
             CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS deleted_photo_selections (request_id TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS writes (
                 id TEXT PRIMARY KEY, target TEXT NOT NULL, before_json TEXT NOT NULL,
                 expected_json TEXT NOT NULL, status TEXT NOT NULL, result_json TEXT NOT NULL,
                 at TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS program_submissions (
                 id TEXT PRIMARY KEY, state TEXT NOT NULL, finished INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS scenarios (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL, graph TEXT NOT NULL,
                 schedule TEXT, enabled INTEGER NOT NULL DEFAULT 0,
                 revision INTEGER NOT NULL DEFAULT 1, updated TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS runs (
                 id TEXT PRIMARY KEY,
                 scenario_id TEXT NOT NULL REFERENCES scenarios(id) ON DELETE CASCADE,
                 scenario_revision INTEGER NOT NULL, trigger TEXT NOT NULL,
                 status TEXT NOT NULL, envelope TEXT, cursor TEXT, error TEXT,
                 started TEXT NOT NULL, finished TEXT, dry INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS run_steps (
                 run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                 node_id TEXT NOT NULL, seq INTEGER NOT NULL, status TEXT NOT NULL,
                 input TEXT, output TEXT, error TEXT, started TEXT NOT NULL, finished TEXT,
                 PRIMARY KEY (run_id, node_id, seq)
             );
             CREATE TABLE IF NOT EXISTS approvals (
                 run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                 node_id TEXT NOT NULL, message TEXT NOT NULL, created TEXT NOT NULL,
                 decided TEXT, decision TEXT, PRIMARY KEY (run_id, node_id)
             );
             CREATE INDEX IF NOT EXISTS runs_scenario ON runs(scenario_id, started DESC);
             CREATE INDEX IF NOT EXISTS run_steps_order ON run_steps(run_id, seq);
             CREATE INDEX IF NOT EXISTS approvals_run ON approvals(run_id);",
        )?;
        // Мягкая миграция: признак холостого прогона появился после первой версии схемы.
        let _ = connection.execute(
            "ALTER TABLE runs ADD COLUMN dry INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = connection.execute("ALTER TABLE run_steps ADD COLUMN node TEXT", []);
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    /// Доступ к соединению для модулей со своей схемой (сценарии, прогоны).
    pub fn connection(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.connection.lock().map_err(Error::internal)
    }

    pub fn list(&self, kind: Option<&str>) -> Result<Vec<Draft>> {
        let connection = self.connection.lock().map_err(Error::internal)?;
        let mut statement = connection.prepare(
            "SELECT id,kind,title,body,revision,updated FROM drafts
             WHERE (?1 IS NULL OR kind=?1) ORDER BY updated DESC, rowid DESC",
        )?;
        let rows = statement.query_map([kind], row_to_draft)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get(&self, id: &str) -> Result<Draft> {
        let connection = self.connection.lock().map_err(Error::internal)?;
        lookup(&connection, id)
    }

    pub fn save(&self, id: Option<&str>, input: DraftInput) -> Result<Draft> {
        if !["excursion", "tour", "dzen", "article", "photos"].contains(&input.kind.as_str()) {
            return Err(Error::bad("Неизвестный тип черновика"));
        }
        let title = input.title.trim();
        if title.is_empty() || title.chars().count() > 240 || !input.body.is_object() {
            return Err(Error::bad("Укажите название и содержимое черновика"));
        }
        let body = serde_json::to_string(&input.body).map_err(Error::internal)?;
        let mut connection = self.connection.lock().map_err(Error::internal)?;
        let tx = connection.transaction()?;
        let new_id = Uuid::new_v4().to_string();
        let id = match id {
            Some(id) => {
                let old = lookup(&tx, id)?;
                if Some(old.revision) != input.revision || old.kind != input.kind {
                    return Err(Error::conflict(
                        "Черновик изменился. Перечитайте его перед сохранением",
                    ));
                }
                if old.title == title && old.body == input.body {
                    return Ok(old);
                }
                tx.execute(
                    "UPDATE drafts SET title=?2, body=?3, revision=revision+1, updated=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",
                    params![id, title, body]
                )?;
                id
            }
            None => {
                if input.kind == "photos"
                    && let Some(request_id) = input.body["assistantRequest"].as_str()
                    && photo_selection_deleted(&tx, request_id)?
                {
                    return Err(Error::conflict("Эта подборка удалена"));
                }
                tx.execute(
                    "INSERT INTO drafts VALUES (?1,?2,?3,?4,1,strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                    params![new_id, input.kind, title, body]
                )?;
                &new_id
            }
        };
        tx.execute(
            "INSERT INTO revisions SELECT id,revision,title,body,updated FROM drafts WHERE id=?1",
            [id],
        )?;
        let draft = lookup(&tx, id)?;
        tx.commit()?;
        Ok(draft)
    }

    pub fn history(&self, id: &str) -> Result<Vec<Value>> {
        let connection = self.connection.lock().map_err(Error::internal)?;
        let mut stmt = connection.prepare(
            "SELECT revision,title,body,updated FROM revisions WHERE draft_id=?1 ORDER BY revision DESC"
        )?;
        let rows = stmt.query_map([id], |row| {
            let body: String = row.get(2)?;
            Ok(json!({
                "revision": row.get::<_,i64>(0)?, "title": row.get::<_,String>(1)?,
                "body": parse_sql_json(&body)?, "updated": row.get::<_,String>(3)?
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn delete(&self, id: &str, revision: i64) -> Result<()> {
        let mut connection = self.connection.lock().map_err(Error::internal)?;
        let tx = connection.transaction()?;
        let removed: Option<Option<String>> = tx
            .query_row(
                "DELETE FROM drafts WHERE id=?1 AND revision=?2
             RETURNING CASE WHEN kind='photos' AND json_type(body,'$.assistantRequest')='text'
                THEN json_extract(body,'$.assistantRequest') END",
                params![id, revision],
                |row| row.get(0),
            )
            .optional()?;
        let Some(request_id) = removed else {
            return Err(Error::conflict("Версия черновика изменилась"));
        };
        if let Some(request_id) = request_id {
            tx.execute(
                "INSERT OR IGNORE INTO deleted_photo_selections VALUES (?1)",
                [request_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn photo_selection_deleted(&self, request_id: &str) -> Result<bool> {
        let connection = self.connection()?;
        photo_selection_deleted(&connection, request_id)
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        let connection = self.connection.lock().map_err(Error::internal)?;
        Ok(connection
            .query_row("SELECT value FROM settings WHERE key=?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn put_setting(&self, key: &str, value: &str) -> Result<()> {
        self.connection.lock().map_err(Error::internal)?.execute(
            "INSERT INTO settings VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    pub fn remove_setting(&self, key: &str) -> Result<()> {
        self.connection
            .lock()
            .map_err(Error::internal)?
            .execute("DELETE FROM settings WHERE key=?1", [key])?;
        Ok(())
    }

    pub fn preference(&self, agent: &str) -> Result<Option<String>> {
        self.setting(agent)
    }

    pub fn set_preference(&self, agent: &str, choice: &str) -> Result<()> {
        self.put_setting(agent, choice)
    }

    pub fn ensure_write_resolved(&self, target: &str) -> Result<()> {
        let connection = self.connection.lock().map_err(Error::internal)?;
        if connection.query_row(
            "SELECT 1 FROM writes WHERE target=?1 AND status IN ('sending','uncertain') LIMIT 1",
            [target], |_| Ok(())
        ).optional()?.is_some() {
            return Err(Error::conflict("Предыдущая запись требует сверки. Откройте журнал админки."));
        }
        Ok(())
    }

    pub fn start_write(
        &self,
        target: &str,
        before: &Value,
        expected: &Value,
        unique: bool,
    ) -> Result<String> {
        let connection = self.connection.lock().map_err(Error::internal)?;
        if unique && connection.query_row(
            "SELECT 1 FROM writes WHERE target=?1 AND status IN ('sending','uncertain','verified') LIMIT 1",
            [target], |_| Ok(())
        ).optional()?.is_some() {
            return Err(Error::conflict("Черновик уже отправляли. Проверьте результат в журнале админки"));
        }
        let id = Uuid::new_v4().to_string();
        connection.execute(
            "INSERT INTO writes VALUES (?1,?2,?3,?4,'sending','null',strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![id,target,before.to_string(),expected.to_string()]
        )?;
        Ok(id)
    }

    pub fn record_write(&self, id: &str, status: &str, result: &Value) -> Result<()> {
        self.connection.lock().map_err(Error::internal)?.execute(
            "UPDATE writes SET status=?2,result_json=json_patch(result_json,?3) WHERE id=?1",
            params![id, status, result.to_string()],
        )?;
        Ok(())
    }

    pub fn writes(&self) -> Result<Vec<Value>> {
        let connection = self.connection.lock().map_err(Error::internal)?;
        let mut statement = connection.prepare(
            "SELECT id,target,status,result_json,at FROM writes ORDER BY at DESC LIMIT 50",
        )?;
        let rows = statement.query_map([], |row| {
            let result: String = row.get(3)?;
            Ok(json!({
                "id": row.get::<_,String>(0)?, "target": row.get::<_,String>(1)?,
                "status": row.get::<_,String>(2)?, "result": parse_sql_json(&result)?,
                "at": row.get::<_,String>(4)?
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn photo_selection_deleted(connection: &Connection, request_id: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM deleted_photo_selections WHERE request_id=?1)",
        [request_id],
        |row| row.get(0),
    )?)
}

fn lookup(connection: &Connection, id: &str) -> Result<Draft> {
    connection
        .query_row(
            "SELECT id,kind,title,body,revision,updated FROM drafts WHERE id=?1",
            [id],
            row_to_draft,
        )
        .optional()?
        .ok_or_else(|| Error::missing("Черновик не найден"))
}

fn row_to_draft(row: &rusqlite::Row<'_>) -> rusqlite::Result<Draft> {
    let body: String = row.get(3)?;
    Ok(Draft {
        id: row.get(0)?,
        kind: row.get(1)?,
        title: row.get(2)?,
        body: parse_sql_json(&body)?,
        revision: row.get(4)?,
        updated: row.get(5)?,
    })
}

fn parse_sql_json(text: &str) -> rusqlite::Result<Value> {
    serde_json::from_str(text).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_photo_selection_cannot_be_saved_again() {
        let store = Store::open(Path::new(":memory:")).unwrap();
        let input = |request_id: &str| DraftInput {
            kind: "photos".into(),
            title: "Новая Голландия".into(),
            body: json!({"assistantRequest":request_id}),
            revision: None,
        };
        let draft = store.save(None, input("first")).unwrap();
        assert!(store.delete(&draft.id, draft.revision + 1).is_err());
        assert!(!store.photo_selection_deleted("first").unwrap());

        store.delete(&draft.id, draft.revision).unwrap();
        assert!(store.photo_selection_deleted("first").unwrap());
        assert!(store.save(None, input("first")).is_err());
        assert!(store.save(None, input("second")).is_ok());
    }
}

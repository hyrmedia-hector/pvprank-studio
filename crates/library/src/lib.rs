mod project;

use directories::ProjectDirs;
pub use project::MAX_PROJECT_BYTES;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{env, fs, path::PathBuf};
use studio_analysis::{DATA_SHA256, ENGINE, METHOD};
use studio_formats::{Draft, setup, snapshot};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Revision {
    pub id: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub parent: Option<String>,
    pub draft: Draft,
    pub created: String,
    pub data_sha256: String,
    pub engine: String,
    pub method: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Publication {
    pub format_id: String,
    pub slug: String,
    pub version: u32,
    pub set_id: String,
    pub snapshot: String,
}

pub struct Library(Connection);

fn error(e: impl std::fmt::Display) -> String {
    format!("Cannot access local revisions. {e}")
}

impl Library {
    pub fn open() -> Result<Self, String> {
        let dir = match env::var_os("PVPRANK_STUDIO_HOME") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => ProjectDirs::from("win", "PvPRank", "Studio")
                .ok_or("No application data directory.")?
                .data_local_dir()
                .to_owned(),
        };
        fs::create_dir_all(&dir).map_err(error)?;
        Self::prepare(Connection::open(dir.join("studio.sqlite3")).map_err(error)?)
    }

    fn prepare(db: Connection) -> Result<Self, String> {
        db.pragma_update(None, "foreign_keys", true)
            .map_err(error)?;
        let schema: i64 = db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(error)?;
        if !(0..=3).contains(&schema) {
            return Err(format!(
                "Library version {schema} is unsupported. Open it with a newer Studio build."
            ));
        }
        if schema < 2 {
            let tx = db.unchecked_transaction().map_err(error)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS revision (
                    id INTEGER PRIMARY KEY,
                    parent INTEGER REFERENCES revision(id),
                    draft TEXT NOT NULL,
                    created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    digest TEXT NOT NULL, engine TEXT NOT NULL, method TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS revision_parent ON revision(parent);
                CREATE TABLE IF NOT EXISTS snapshot (digest TEXT PRIMARY KEY, data TEXT NOT NULL);
                PRAGMA user_version = 2;",
            )
            .map_err(error)?;
            tx.execute(
                "INSERT OR IGNORE INTO snapshot(digest,data) VALUES (?1,?2)",
                params![DATA_SHA256, project::GAME_MASTER],
            )
            .map_err(error)?;
            tx.commit().map_err(error)?;
        }
        if schema < 3 {
            let tx = db.unchecked_transaction().map_err(error)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS publication (
                    revision INTEGER NOT NULL REFERENCES revision(id),
                    format_id TEXT NOT NULL, receipt TEXT NOT NULL,
                    UNIQUE(revision, format_id)
                );
                PRAGMA user_version = 3;",
            )
            .map_err(error)?;
            tx.commit().map_err(error)?;
        }
        Ok(Self(db))
    }

    pub fn save(&self, draft: &Draft, parent: Option<&str>) -> Result<String, String> {
        setup(snapshot()?, draft)?;
        let json = serde_json::to_string(draft).map_err(error)?;
        let parent = parent.map(parse_id).transpose()?;
        let tx = self.0.unchecked_transaction().map_err(error)?;
        if let Some(id) = parent {
            project::check_capacity(&tx, id)?;
        }
        let saved = tx
            .execute(
                "INSERT INTO revision(parent,draft,digest,engine,method)
                 SELECT ?1,?2,?3,?4,?5 WHERE ?1 IS NULL OR EXISTS (
                    SELECT 1 FROM revision WHERE id = ?1 AND digest = ?3
                 )",
                params![parent, json, DATA_SHA256, ENGINE, METHOD],
            )
            .map_err(error)?;
        if saved == 0 {
            return Err("Select an existing parent revision on the current snapshot.".into());
        }
        let id = tx.last_insert_rowid();
        tx.commit().map_err(error)?;
        Ok(id.to_string())
    }

    pub fn record_publication(&self, id: &str, receipt: &Publication) -> Result<(), String> {
        self.0
            .execute(
                "INSERT INTO publication(revision, format_id, receipt) VALUES (?1, ?2, ?3)
            ON CONFLICT(revision, format_id) DO UPDATE SET receipt=excluded.receipt",
                params![
                    parse_id(id)?,
                    receipt.format_id,
                    serde_json::to_string(receipt).map_err(error)?
                ],
            )
            .map_err(error)?;
        Ok(())
    }

    pub fn last_publication(&self, id: &str) -> Result<Option<Publication>, String> {
        let record: Option<String> = self
            .0
            .query_row(
                "SELECT receipt FROM publication WHERE revision=?1 ORDER BY rowid DESC LIMIT 1",
                params![parse_id(id)?],
                |row| row.get(0),
            )
            .optional()
            .map_err(error)?;
        record
            .map(|s| serde_json::from_str(&s).map_err(error))
            .transpose()
    }

    pub fn revision(&self, id: &str) -> Result<Revision, String> {
        let unknown = || format!("Unknown revision {id}.");
        let id = parse_id(id).map_err(|_| unknown())?;
        let mut stmt = self
            .0
            .prepare(
                "SELECT id,parent,draft,created,digest,engine,method FROM revision WHERE id = ?1",
            )
            .map_err(error)?;
        Self::revisions(stmt.query([id]).map_err(error)?)?
            .pop()
            .ok_or_else(unknown)
    }

    pub fn history(&self) -> Result<Vec<Revision>, String> {
        let mut stmt = self.0.prepare(
            "SELECT id,parent,draft,created,digest,engine,method FROM revision ORDER BY id DESC",
        ).map_err(error)?;
        Self::revisions(stmt.query([]).map_err(error)?)
    }

    fn revisions(mut rows: rusqlite::Rows<'_>) -> Result<Vec<Revision>, String> {
        let mut result = Vec::new();
        while let Some(row) = rows.next().map_err(error)? {
            let json: String = row.get(2).map_err(error)?;
            result.push(Revision {
                id: row.get::<_, i64>(0).map_err(error)?.to_string(),
                parent: row
                    .get::<_, Option<i64>>(1)
                    .map_err(error)?
                    .map(|v| v.to_string()),
                draft: serde_json::from_str(&json).map_err(error)?,
                created: row.get(3).map_err(error)?,
                data_sha256: row.get(4).map_err(error)?,
                engine: row.get(5).map_err(error)?,
                method: row.get(6).map_err(error)?,
            });
        }
        Ok(result)
    }
}

fn parse_id(id: &str) -> Result<i64, String> {
    id.parse::<i64>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == id)
        .ok_or_else(|| "Invalid revision ID.".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_branch_preserves_its_parent_and_rejects_invalid_edits() {
        let db = Library::prepare(Connection::open_in_memory().unwrap()).unwrap();
        let mut d = Draft::default();
        let parent = db.save(&d, None).unwrap();
        d.shields = 0;
        db.save(&d, Some(&parent)).unwrap();
        d.shields = 2;
        db.save(&d, Some(&parent)).unwrap();
        assert!(db.save(&d, Some("999")).is_err());
        d.shields = 3;
        assert!(db.save(&d, Some(&parent)).is_err());
        let rows = db.history().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].draft, Draft::default());
        assert_eq!(rows[1].parent.as_ref(), Some(&parent));
        assert_eq!(rows[0].parent.as_ref(), Some(&parent));
        assert_eq!(rows[0].draft.shields, 2);
    }
    #[test]
    fn revision_lookup_requires_an_exact_saved_id() {
        let db = Library::prepare(Connection::open_in_memory().unwrap()).unwrap();
        let id = db.save(&Draft::default(), None).unwrap();
        assert_eq!(id, "1");
        assert_eq!(db.revision(&id).unwrap().draft, Draft::default());
        for invalid in [
            "",
            "0",
            "2",
            "01",
            "+1",
            "-1",
            " 1",
            "1 ",
            "1.0",
            "1e0",
            "abc",
            "9223372036854775808",
        ] {
            assert_eq!(
                db.revision(invalid).unwrap_err(),
                format!("Unknown revision {invalid}.")
            );
        }
    }

    #[test]
    fn revision_lookup_decodes_only_the_selected_row() {
        let db = Library::prepare(Connection::open_in_memory().unwrap()).unwrap();
        let valid = db.save(&Draft::default(), None).unwrap();
        let damaged = db.save(&Draft::default(), None).unwrap();
        db.0.execute("UPDATE revision SET draft = '{' WHERE id = ?1", [&damaged])
            .unwrap();
        assert_eq!(db.revision(&valid).unwrap().draft, Draft::default());
        assert_eq!(
            db.revision(&damaged).unwrap_err(),
            db.history().unwrap_err()
        );
    }

    #[test]
    fn publication_links_stay_local_and_do_not_follow_a_copy() {
        let db = Library::prepare(Connection::open_in_memory().unwrap()).unwrap();
        let id = db.save(&Draft::default(), None).unwrap();
        let receipt = Publication {
            format_id: "fmt_local".into(),
            slug: "fixture-name".into(),
            version: 1,
            set_id: "set_example".into(),
            snapshot: "fixture-data".into(),
        };
        db.record_publication(&id, &receipt).unwrap();
        assert_eq!(db.last_publication(&id).unwrap(), Some(receipt));
        let archive = db.export_project(&id).unwrap();
        assert!(!archive.contains("fixture-name"));
        let imported = db.import_project(&archive).unwrap();
        assert!(db.last_publication(&imported.id).unwrap().is_none());
    }

    #[test]
    fn unknown_schemas_are_read_protected() {
        let db = Connection::open_in_memory().unwrap();
        db.pragma_update(None, "user_version", 4).unwrap();
        assert!(Library::prepare(db).is_err());
    }
}

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaStreamRecord {
    pub stream_id: String,
    pub url: String,
    pub host: String,
    pub content_type: String,
    pub total_size: Option<u64>,
    pub received_bytes: u64,
    pub is_complete: bool,
    pub raw_path: String,
    pub exported_mp4_path: Option<String>,
    pub modal_id: Option<String>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub search_keyword: Option<String>,
    pub tags: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub query: Option<String>,
    pub modal_id: Option<String>,
    pub author: Option<String>,
    pub content_type: Option<String>,
    pub min_size: Option<u64>,
    pub complete_only: bool,
    pub limit: usize,
}

#[derive(Clone)]
pub struct MediaStore {
    conn: Arc<Mutex<Connection>>,
}

impl MediaStore {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open sqlite db at {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS media_streams (
                stream_id TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                host TEXT NOT NULL,
                content_type TEXT NOT NULL,
                total_size INTEGER,
                received_bytes INTEGER NOT NULL DEFAULT 0,
                is_complete INTEGER NOT NULL DEFAULT 0,
                raw_path TEXT NOT NULL,
                exported_mp4_path TEXT,
                modal_id TEXT,
                title TEXT,
                author TEXT,
                search_keyword TEXT,
                tags TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_media_modal_id ON media_streams(modal_id);
            CREATE INDEX IF NOT EXISTS idx_media_complete ON media_streams(is_complete);
            CREATE INDEX IF NOT EXISTS idx_media_updated ON media_streams(updated_at DESC);

            CREATE TABLE IF NOT EXISTS stream_ranges (
                stream_id TEXT NOT NULL,
                range_start INTEGER NOT NULL,
                range_end INTEGER NOT NULL,
                PRIMARY KEY (stream_id, range_start, range_end),
                FOREIGN KEY (stream_id) REFERENCES media_streams(stream_id) ON DELETE CASCADE
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS media_fts USING fts5(
                stream_id UNINDEXED,
                modal_id,
                title,
                author,
                search_keyword,
                tags,
                url,
                tokenize='unicode61'
            );
            "#,
        )?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn upsert_stream_segment(
        &self,
        stream_id: &str,
        url: &str,
        host: &str,
        content_type: &str,
        raw_path: &str,
        range_start: u64,
        range_end_inclusive: u64,
        total_size: Option<u64>,
        modal_id: Option<&str>,
        search_keyword: Option<&str>,
    ) -> Result<MediaStreamRecord> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("sqlite mutex poisoned");

        conn.execute(
            r#"
            INSERT INTO media_streams (
                stream_id, url, host, content_type, total_size, received_bytes, is_complete,
                raw_path, modal_id, search_keyword, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, ?6, ?7, ?8, ?9, ?9)
            ON CONFLICT(stream_id) DO UPDATE SET
                content_type = excluded.content_type,
                total_size = COALESCE(excluded.total_size, media_streams.total_size),
                modal_id = COALESCE(excluded.modal_id, media_streams.modal_id),
                search_keyword = COALESCE(excluded.search_keyword, media_streams.search_keyword),
                updated_at = excluded.updated_at
            "#,
            params![
                stream_id,
                url,
                host,
                content_type,
                total_size.map(|v| v as i64),
                raw_path,
                modal_id,
                search_keyword,
                now,
            ],
        )?;

        conn.execute(
            r#"
            INSERT OR IGNORE INTO stream_ranges (stream_id, range_start, range_end)
            VALUES (?1, ?2, ?3)
            "#,
            params![stream_id, range_start as i64, range_end_inclusive as i64],
        )?;

        let (merged_bytes, is_complete) =
            recompute_coverage(&conn, stream_id, total_size)?;

        conn.execute(
            r#"
            UPDATE media_streams
            SET received_bytes = ?1, is_complete = ?2, updated_at = ?3
            WHERE stream_id = ?4
            "#,
            params![merged_bytes as i64, is_complete as i64, now, stream_id],
        )?;

        let record = fetch_stream_by_id(&conn, stream_id)?
            .context("stream record missing immediately after upsert")?;
        refresh_fts_row(&conn, &record)?;
        Ok(record)
    }

    pub fn update_metadata(
        &self,
        stream_id: &str,
        modal_id: Option<&str>,
        title: Option<&str>,
        author: Option<&str>,
        search_keyword: Option<&str>,
        tags: Option<&str>,
    ) -> Result<Option<MediaStreamRecord>> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let affected = conn.execute(
            r#"
            UPDATE media_streams SET
                modal_id = COALESCE(?1, modal_id),
                title = COALESCE(?2, title),
                author = COALESCE(?3, author),
                search_keyword = COALESCE(?4, search_keyword),
                tags = COALESCE(?5, tags),
                updated_at = ?6
            WHERE stream_id = ?7
            "#,
            params![modal_id, title, author, search_keyword, tags, now, stream_id],
        )?;
        if affected == 0 {
            return Ok(None);
        }
        let rec = fetch_stream_by_id(&conn, stream_id)?;
        if let Some(ref r) = rec {
            refresh_fts_row(&conn, r)?;
        }
        Ok(rec)
    }

    pub fn set_exported_mp4(&self, stream_id: &str, mp4_path: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        conn.execute(
            "UPDATE media_streams SET exported_mp4_path = ?1, updated_at = ?2 WHERE stream_id = ?3",
            params![mp4_path, now, stream_id],
        )?;
        Ok(())
    }

    pub fn get_stream(&self, stream_id: &str) -> Result<Option<MediaStreamRecord>> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        fetch_stream_by_id(&conn, stream_id)
    }

    pub fn list_streams(&self, limit: usize) -> Result<Vec<MediaStreamRecord>> {
        self.search(&SearchFilter {
            limit: if limit == 0 { 50 } else { limit },
            ..Default::default()
        })
    }

    pub fn search(&self, filter: &SearchFilter) -> Result<Vec<MediaStreamRecord>> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let limit = if filter.limit == 0 { 50 } else { filter.limit };

        let mut sql = String::from(
            "SELECT m.stream_id, m.url, m.host, m.content_type, m.total_size, m.received_bytes, \
             m.is_complete, m.raw_path, m.exported_mp4_path, m.modal_id, m.title, m.author, \
             m.search_keyword, m.tags, m.created_at, m.updated_at \
             FROM media_streams m ",
        );

        let mut conditions: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(ref q) = filter.query {
            let trimmed = q.trim();
            if !trimmed.is_empty() {
                // Combine FTS5 match with substring fallback so CJK partial tokens also match reliably.
                let like_pattern = format!("%{trimmed}%");
                conditions.push(
                    "(m.stream_id IN (SELECT stream_id FROM media_fts WHERE media_fts MATCH ?) \
                     OR COALESCE(m.title, '') LIKE ? \
                     OR COALESCE(m.author, '') LIKE ? \
                     OR COALESCE(m.search_keyword, '') LIKE ? \
                     OR COALESCE(m.tags, '') LIKE ? \
                     OR COALESCE(m.modal_id, '') LIKE ? \
                     OR m.url LIKE ?)"
                        .to_string(),
                );
                // Quote the FTS5 query safely.
                let escaped_fts = format!("\"{}\"", trimmed.replace('"', "\"\""));
                values.push(escaped_fts.into());
                for _ in 0..6 {
                    values.push(like_pattern.clone().into());
                }
            }
        }

        if let Some(ref mid) = filter.modal_id {
            conditions.push("m.modal_id = ?".to_string());
            values.push(mid.clone().into());
        }
        if let Some(ref author) = filter.author {
            conditions.push("COALESCE(m.author, '') LIKE ?".to_string());
            values.push(format!("%{author}%").into());
        }
        if let Some(ref ct) = filter.content_type {
            conditions.push("m.content_type LIKE ?".to_string());
            values.push(format!("%{ct}%").into());
        }
        if let Some(min_size) = filter.min_size {
            conditions.push("m.received_bytes >= ?".to_string());
            values.push((min_size as i64).into());
        }
        if filter.complete_only {
            conditions.push("m.is_complete = 1".to_string());
        }

        if !conditions.is_empty() {
            sql.push_str("WHERE ");
            sql.push_str(&conditions.join(" AND "));
            sql.push(' ');
        }

        sql.push_str("ORDER BY m.updated_at DESC LIMIT ?");
        values.push((limit as i64).into());

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), row_to_record)?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row?);
        }
        Ok(results)
    }
}

fn recompute_coverage(
    conn: &Connection,
    stream_id: &str,
    hint_total_size: Option<u64>,
) -> Result<(u64, bool)> {
    let db_total: Option<i64> = conn
        .query_row(
            "SELECT total_size FROM media_streams WHERE stream_id = ?1",
            params![stream_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();

    let total_size = hint_total_size.or_else(|| db_total.map(|v| v as u64));

    let mut stmt = conn.prepare(
        "SELECT range_start, range_end FROM stream_ranges WHERE stream_id = ?1 ORDER BY range_start ASC, range_end ASC",
    )?;
    let raw_ranges: Vec<(u64, u64)> = stmt
        .query_map(params![stream_id], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    if raw_ranges.is_empty() {
        return Ok((0, false));
    }

    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in raw_ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1.saturating_add(1) {
                if end > last.1 {
                    last.1 = end;
                }
            } else {
                merged.push((start, end));
            }
        } else {
            merged.push((start, end));
        }
    }

    let total_covered: u64 = merged.iter().map(|(s, e)| e - s + 1).sum();
    let is_complete = match total_size {
        Some(total) if total > 0 => {
            merged.len() == 1 && merged[0].0 == 0 && merged[0].1 + 1 >= total
        }
        _ => false,
    };

    Ok((total_covered, is_complete))
}

fn refresh_fts_row(conn: &Connection, r: &MediaStreamRecord) -> Result<()> {
    conn.execute(
        "DELETE FROM media_fts WHERE stream_id = ?1",
        params![r.stream_id],
    )?;
    conn.execute(
        "INSERT INTO media_fts (stream_id, modal_id, title, author, search_keyword, tags, url) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            r.stream_id,
            r.modal_id.as_deref().unwrap_or(""),
            r.title.as_deref().unwrap_or(""),
            r.author.as_deref().unwrap_or(""),
            r.search_keyword.as_deref().unwrap_or(""),
            r.tags.as_deref().unwrap_or(""),
            r.url,
        ],
    )?;
    Ok(())
}

fn fetch_stream_by_id(conn: &Connection, stream_id: &str) -> Result<Option<MediaStreamRecord>> {
    conn.query_row(
        "SELECT stream_id, url, host, content_type, total_size, received_bytes, is_complete, \
         raw_path, exported_mp4_path, modal_id, title, author, search_keyword, tags, \
         created_at, updated_at FROM media_streams WHERE stream_id = ?1",
        params![stream_id],
        row_to_record,
    )
    .optional()
    .map_err(Into::into)
}

fn row_to_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<MediaStreamRecord> {
    Ok(MediaStreamRecord {
        stream_id: r.get(0)?,
        url: r.get(1)?,
        host: r.get(2)?,
        content_type: r.get(3)?,
        total_size: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
        received_bytes: r.get::<_, i64>(5)? as u64,
        is_complete: r.get::<_, i64>(6)? != 0,
        raw_path: r.get(7)?,
        exported_mp4_path: r.get(8)?,
        modal_id: r.get(9)?,
        title: r.get(10)?,
        author: r.get(11)?,
        search_keyword: r.get(12)?,
        tags: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn merges_overlapping_and_out_of_order_ranges() {
        let dir = tempdir().unwrap();
        let store = MediaStore::open(&dir.path().join("index.db")).unwrap();

        let rec1 = store
            .upsert_stream_segment(
                "abc",
                "https://cdn.example.com/v.mp4",
                "cdn.example.com",
                "video/mp4",
                "/tmp/abc.mp4",
                50,
                99,
                Some(100),
                Some("7723612505989336370"),
                Some("AAA宇宙边角料"),
            )
            .unwrap();
        assert!(!rec1.is_complete);
        assert_eq!(rec1.received_bytes, 50);

        let rec2 = store
            .upsert_stream_segment(
                "abc",
                "https://cdn.example.com/v.mp4",
                "cdn.example.com",
                "video/mp4",
                "/tmp/abc.mp4",
                0,
                59,
                Some(100),
                None,
                None,
            )
            .unwrap();
        assert!(rec2.is_complete);
        assert_eq!(rec2.received_bytes, 100);

        let hits = store
            .search(&SearchFilter {
                query: Some("宇宙边角料".into()),
                complete_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].modal_id.as_deref(), Some("7723612505989336370"));
    }
}

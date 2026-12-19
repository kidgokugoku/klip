use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use image::{ImageFormat, ImageReader};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use thiserror::Error;
use ulid::Ulid;

use crate::classify::{classify_text, compact_title};
use crate::config::RetentionMode;
use crate::model::{ClipDetail, ClipItem, ClipKind, ClipQuery, NewClipInput, SyncEvent, SyncOp};

const CLIP_SELECT_WITH_TEXT: &str = r#"
            SELECT id, content_hash, kind, title, preview_text, color_css,
                   source_app, source_device, char_count, word_count,
                   image_width, image_height, byte_size, copy_count,
                   pinned, first_copied_at, last_copied_at, updated_at,
                   last_used_at, deleted_at, thumb_path, blob_path, text_content
            FROM clips WHERE id = ?1 AND deleted_at IS NULL
            "#;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("image error: {0}")]
    Image(#[from] image::ImageError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid clip input: {0}")]
    InvalidInput(String),
}

pub struct ClipStore {
    data_dir: PathBuf,
    blobs_dir: PathBuf,
    conn: Connection,
}

impl ClipStore {
    pub fn open(data_dir: &Path) -> Result<Self, StorageError> {
        let blobs_dir = data_dir.join("blobs");
        let thumbs_dir = data_dir.join("thumbs");
        fs::create_dir_all(&blobs_dir)?;
        fs::create_dir_all(&thumbs_dir)?;

        let db_path = data_dir.join("klip.sqlite");
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // Amortize checkpoints over bursts of captures and their index writes.
        conn.pragma_update(None, "wal_autocheckpoint", 4096)?;
        conn.pragma_update(None, "cache_size", -8192)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let mut store = Self {
            data_dir: data_dir.to_path_buf(),
            blobs_dir,
            conn,
        };
        store.migrate()?;
        Ok(store)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn blobs_dir(&self) -> &Path {
        &self.blobs_dir
    }

    fn migrate(&mut self) -> Result<(), StorageError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS clips (
                id TEXT PRIMARY KEY,
                content_hash TEXT NOT NULL UNIQUE,
                kind TEXT NOT NULL,
                title TEXT NOT NULL,
                preview_text TEXT,
                text_content TEXT,
                color_css TEXT,
                source_app TEXT,
                source_device TEXT NOT NULL,
                char_count INTEGER,
                word_count INTEGER,
                image_width INTEGER,
                image_height INTEGER,
                byte_size INTEGER NOT NULL,
                copy_count INTEGER NOT NULL DEFAULT 1,
                pinned INTEGER NOT NULL DEFAULT 0,
                first_copied_at INTEGER NOT NULL,
                last_copied_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                last_used_at INTEGER,
                deleted_at INTEGER,
                blob_path TEXT,
                thumb_path TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_clips_order
                ON clips (deleted_at, pinned DESC, last_copied_at DESC);

            CREATE TABLE IF NOT EXISTS pending_events (
                event_id TEXT PRIMARY KEY,
                created_at INTEGER NOT NULL,
                payload_json TEXT NOT NULL,
                blob_hash TEXT
            );

            CREATE TABLE IF NOT EXISTS seen_remote_events (
                object_key TEXT PRIMARY KEY,
                processed_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sync_state (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            "#,
        )?;

        let has_column = |name: &str| {
            tx.prepare("SELECT 1 FROM pragma_table_info('clips') WHERE name = ?")?
                .exists([name])
        };
        if !has_column("last_used_at")? {
            tx.execute("ALTER TABLE clips ADD COLUMN last_used_at INTEGER", [])?;
        }
        // An implicit SQLite rowid can change during VACUUM. Persist a stable
        // document number and rebuild once from live rows, including old stores
        // whose FTS rows were missing or out of sync with their source apps.
        if !has_column("search_id")? {
            tx.execute_batch(
                r#"
                ALTER TABLE clips ADD COLUMN search_id INTEGER;
                DROP INDEX IF EXISTS idx_clips_kind;
                UPDATE clips SET search_id = rowid;
                CREATE VIRTUAL TABLE clip_search USING fts5(
                    title, text_content, source_app, tokenize = 'unicode61',
                    content = '', contentless_delete = 1
                );
                INSERT INTO clip_search(rowid, title, text_content, source_app)
                    SELECT search_id, title, text_content, source_app
                    FROM clips WHERE deleted_at IS NULL;
                DROP TABLE IF EXISTS clips_fts;

                CREATE TABLE clip_counts (
                    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                    total INTEGER NOT NULL CHECK(total >= 0),
                    unpinned INTEGER NOT NULL CHECK(unpinned BETWEEN 0 AND total)
                );
                INSERT INTO clip_counts
                SELECT 1, COUNT(*), COUNT(*) FILTER (WHERE pinned = 0)
                FROM clips WHERE deleted_at IS NULL;
                "#,
            )?;
        }
        tx.execute_batch(
            r#"
            CREATE UNIQUE INDEX IF NOT EXISTS idx_clips_search_id ON clips(search_id);
            CREATE INDEX IF NOT EXISTS idx_clips_effective
                ON clips (deleted_at, pinned DESC, COALESCE(last_used_at, last_copied_at) DESC, last_copied_at DESC);
            CREATE INDEX IF NOT EXISTS idx_clips_kind_effective
                ON clips (deleted_at, kind, pinned DESC, COALESCE(last_used_at, last_copied_at) DESC, last_copied_at DESC);

            -- Retention and panel refresh run after every capture. Keep these
            -- counts in the same transaction, even for writes from the CLI.
            CREATE TRIGGER IF NOT EXISTS clips_count_insert AFTER INSERT ON clips
            WHEN new.deleted_at IS NULL
            BEGIN
                UPDATE clip_counts SET total = total + 1, unpinned = unpinned + (new.pinned = 0);
            END;
            CREATE TRIGGER IF NOT EXISTS clips_count_update AFTER UPDATE OF pinned, deleted_at ON clips
            WHEN (old.deleted_at IS NULL) != (new.deleted_at IS NULL) OR old.pinned != new.pinned
            BEGIN
                UPDATE clip_counts SET
                    total = total + (new.deleted_at IS NULL) - (old.deleted_at IS NULL),
                    unpinned = unpinned + (new.deleted_at IS NULL AND new.pinned = 0)
                                        - (old.deleted_at IS NULL AND old.pinned = 0);
            END;
            CREATE TRIGGER IF NOT EXISTS clips_delete AFTER DELETE ON clips
            WHEN old.deleted_at IS NULL
            BEGIN
                DELETE FROM clip_search WHERE rowid = old.search_id;
                UPDATE clip_counts SET total = total - 1, unpinned = unpinned - (old.pinned = 0);
            END;

            CREATE TRIGGER IF NOT EXISTS clips_search_insert AFTER INSERT ON clips
            BEGIN
                UPDATE clips SET search_id = (SELECT IFNULL(MAX(search_id), 0) + 1 FROM clips)
                WHERE rowid = new.rowid;
                INSERT INTO clip_search(rowid, title, text_content, source_app)
                SELECT search_id, title, text_content, source_app FROM clips
                WHERE rowid = new.rowid AND deleted_at IS NULL;
            END;
            CREATE TRIGGER IF NOT EXISTS clips_search_update
            AFTER UPDATE OF deleted_at, title, text_content, source_app ON clips
            WHEN old.deleted_at IS NOT new.deleted_at OR old.source_app IS NOT new.source_app
              OR old.title IS NOT new.title OR old.text_content IS NOT new.text_content
            BEGIN
                DELETE FROM clip_search WHERE rowid = old.search_id;
                INSERT INTO clip_search(rowid, title, text_content, source_app)
                SELECT new.search_id, new.title, new.text_content, new.source_app
                WHERE new.deleted_at IS NULL;
            END;
            "#,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    pub fn capture_local(
        &mut self,
        input: NewClipInput,
        device_id: &str,
        device_name: &str,
        queue_sync: bool,
    ) -> Result<Option<ClipItem>, StorageError> {
        self.capture_local_inner(input, device_id, device_name, queue_sync, None)
    }

    /// Like `capture_local`, but reuses a content hash the caller already
    /// computed (e.g. for clipboard self-suppression checks) instead of
    /// hashing the payload a second time.
    pub fn capture_local_hashed(
        &mut self,
        input: NewClipInput,
        device_id: &str,
        device_name: &str,
        queue_sync: bool,
        precomputed_hash: String,
    ) -> Result<Option<ClipItem>, StorageError> {
        self.capture_local_inner(
            input,
            device_id,
            device_name,
            queue_sync,
            Some(precomputed_hash),
        )
    }

    fn capture_local_inner(
        &mut self,
        input: NewClipInput,
        device_id: &str,
        device_name: &str,
        queue_sync: bool,
        precomputed_hash: Option<String>,
    ) -> Result<Option<ClipItem>, StorageError> {
        let now = input.copied_at_ms.unwrap_or_else(Self::now_ms);
        let (
            content_hash,
            kind,
            title,
            preview_text,
            text_content,
            color_css,
            char_count,
            word_count,
            image_width,
            image_height,
            byte_size,
            blob_path,
            thumb_path,
            blob_hash,
        ) = match input.kind {
            ClipKind::Image => {
                let png = input
                    .png_bytes
                    .filter(|b| !b.is_empty())
                    .ok_or_else(|| StorageError::InvalidInput("empty image bytes".into()))?;
                let hash = precomputed_hash.unwrap_or_else(|| sha256_hex(&png));
                let (w, h, b_rel, t_rel) = self.store_image_blob(&hash, &png)?;
                let title = format!("Image ({w}×{h})");
                (
                    hash.clone(),
                    ClipKind::Image,
                    title,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(w),
                    Some(h),
                    png.len() as u64,
                    Some(b_rel),
                    Some(t_rel),
                    Some(hash),
                )
            }
            _ => {
                let raw = input
                    .text
                    .filter(|t| !t.trim().is_empty())
                    .ok_or_else(|| StorageError::InvalidInput("empty text".into()))?;
                let hash = precomputed_hash.unwrap_or_else(|| sha256_hex(raw.as_bytes()));
                let classified = classify_text(&raw);
                let byte_size = raw.len() as u64;
                (
                    hash,
                    classified.kind,
                    if classified.title.is_empty() {
                        compact_title(&raw, 120)
                    } else {
                        classified.title
                    },
                    Some(classified.preview_text),
                    Some(raw),
                    classified.color_css,
                    Some(classified.char_count),
                    Some(classified.word_count),
                    None,
                    None,
                    byte_size,
                    None,
                    None,
                    None,
                )
            }
        };

        let tx = self.conn.transaction()?;
        let item = Self::upsert_record(
            &tx,
            UpsertParams {
                content_hash: &content_hash,
                kind,
                title: &title,
                preview_text: preview_text.as_deref(),
                text_content: text_content.as_deref(),
                color_css: color_css.as_deref(),
                source_app: input.source_app.as_deref(),
                source_device: device_name,
                char_count,
                word_count,
                image_width,
                image_height,
                byte_size,
                copy_count_delta: input.copy_count.unwrap_or(1),
                pinned: input.pinned,
                first_copied_at: now,
                last_copied_at: now,
                updated_at: now,
                blob_path: blob_path.as_deref(),
                thumb_path: thumb_path.as_deref(),
                is_remote: false,
            },
        )?;

        if queue_sync {
            Self::enqueue_op(
                &tx,
                device_id,
                device_name,
                now,
                SyncOp::Upsert {
                    content_hash: item.content_hash.clone(),
                    kind: item.kind,
                    text: text_content,
                    blob_hash: blob_hash.clone(),
                    image_width: item.image_width,
                    image_height: item.image_height,
                    byte_size: item.byte_size,
                    source_app: item.source_app.clone(),
                    first_copied_at: item.first_copied_at,
                    last_copied_at: item.last_copied_at,
                    copy_count: item.copy_count,
                    pinned: item.pinned,
                },
                blob_hash.as_deref(),
            )?;
        }

        tx.commit()?;
        Ok(Some(item))
    }

    pub fn apply_remote_event(
        &mut self,
        event: &SyncEvent,
        blob_png: Option<&[u8]>,
    ) -> Result<Option<ClipItem>, StorageError> {
        match &event.op {
            SyncOp::Upsert {
                content_hash,
                kind,
                text,
                blob_hash,
                image_width,
                image_height,
                byte_size,
                source_app,
                first_copied_at,
                last_copied_at,
                copy_count,
                pinned,
            } => {
                // Respect newer local tombstone if item was deleted later than this event.
                let deleted_at: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT deleted_at FROM clips WHERE content_hash = ?1",
                        params![content_hash],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(del_ts) = deleted_at
                    && del_ts >= *last_copied_at
                {
                    return Ok(None);
                }

                let (
                    title,
                    preview_text,
                    color_css,
                    char_count,
                    word_count,
                    blob_path,
                    thumb_path,
                    w,
                    h,
                ) = match kind {
                    ClipKind::Image => {
                        let (w, h, b_rel, t_rel) = if let Some(png) = blob_png {
                            let hash = blob_hash.as_deref().unwrap_or(content_hash);
                            self.store_image_blob(hash, png)?
                        } else {
                            (
                                image_width.unwrap_or(0),
                                image_height.unwrap_or(0),
                                String::new(),
                                String::new(),
                            )
                        };
                        (
                            format!("Image ({w}×{h})"),
                            None,
                            None,
                            None,
                            None,
                            if b_rel.is_empty() { None } else { Some(b_rel) },
                            if t_rel.is_empty() { None } else { Some(t_rel) },
                            Some(w),
                            Some(h),
                        )
                    }
                    _ => {
                        let raw = text.as_deref().unwrap_or("");
                        let c = classify_text(raw);
                        (
                            c.title,
                            Some(c.preview_text),
                            c.color_css,
                            Some(c.char_count),
                            Some(c.word_count),
                            None,
                            None,
                            None,
                            None,
                        )
                    }
                };

                let item = Self::upsert_record(
                    &self.conn,
                    UpsertParams {
                        content_hash,
                        kind: *kind,
                        title: &title,
                        preview_text: preview_text.as_deref(),
                        text_content: text.as_deref(),
                        color_css: color_css.as_deref(),
                        source_app: source_app.as_deref(),
                        source_device: &event.device_name,
                        char_count,
                        word_count,
                        image_width: w,
                        image_height: h,
                        byte_size: *byte_size,
                        copy_count_delta: *copy_count,
                        pinned: *pinned,
                        first_copied_at: *first_copied_at,
                        last_copied_at: *last_copied_at,
                        updated_at: event.created_at,
                        blob_path: blob_path.as_deref(),
                        thumb_path: thumb_path.as_deref(),
                        is_remote: true,
                    },
                )?;
                Ok(Some(item))
            }
            SyncOp::SetPin {
                content_hash,
                pinned,
                updated_at,
            } => {
                self.conn.execute(
                    "UPDATE clips SET pinned = ?2, updated_at = ?3 WHERE content_hash = ?1 AND updated_at <= ?3",
                    params![content_hash, *pinned as i64, updated_at],
                )?;
                Ok(None)
            }
            SyncOp::Delete {
                content_hash,
                deleted_at,
            } => {
                self.conn.execute(
                    "UPDATE clips SET deleted_at = ?2, updated_at = ?2 WHERE content_hash = ?1 AND updated_at <= ?2",
                    params![content_hash, deleted_at],
                )?;
                Ok(None)
            }
        }
    }

    pub fn query_items(&self, query: &ClipQuery) -> Result<Vec<ClipItem>, StorageError> {
        let limit = query.limit.unwrap_or(100).min(500) as i64;
        let offset = query.offset.unwrap_or(0) as i64;
        let search = query.search.as_deref().unwrap_or("").trim();

        let mut sql = String::from(
            r#"
            SELECT c.id, c.content_hash, c.kind, c.title, c.preview_text, c.color_css,
                   c.source_app, c.source_device, c.char_count, c.word_count,
                   c.image_width, c.image_height, c.byte_size, c.copy_count,
                   c.pinned, c.first_copied_at, c.last_copied_at, c.updated_at,
                   c.last_used_at, c.deleted_at, c.thumb_path, c.blob_path
            FROM clips c
            "#,
        );

        let fts_queries = build_fts_queries(search);
        let mut args: Vec<rusqlite::types::Value> = Vec::new();

        if fts_queries.is_some() {
            sql.push_str(" JOIN clip_search f ON f.rowid = c.search_id ");
        }

        sql.push_str(" WHERE c.deleted_at IS NULL ");

        if let Some((m, _)) = &fts_queries {
            sql.push_str(" AND clip_search MATCH ? ");
            args.push(m.clone().into());
        }
        if let Some(kind) = query.kind {
            sql.push_str(" AND c.kind = ? ");
            args.push(kind.as_str().to_string().into());
        }
        if query.pinned_only {
            sql.push_str(" AND c.pinned = 1 ");
        }

        let tier_order = if let Some((_, content_match)) = fts_queries {
            // An uncorrelated IN builds the content-hit set once. A LEFT JOIN
            // against the FTS query can rescan it for every outer match.
            args.push(content_match.into());
            "CASE WHEN f.rowid IN (SELECT rowid FROM clip_search WHERE clip_search MATCH ?) THEN 0 ELSE 1 END, "
        } else {
            ""
        };
        sql.push_str(&format!(
            " ORDER BY {tier_order}c.pinned DESC, COALESCE(c.last_used_at, c.last_copied_at) DESC, c.last_copied_at DESC, c.rowid LIMIT ? OFFSET ? "
        ));
        args.push(limit.into());
        args.push(offset.into());

        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), row_to_clip_item)?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(items)
    }

    pub fn get_detail(&self, id: &str) -> Result<Option<ClipDetail>, StorageError> {
        let Some((item, text_content)) = self.get_by_id(id)? else {
            return Ok(None);
        };

        // Preview uses the pre-generated thumbnail; the full-size image is
        // loaded on demand via `get_image_data_url`.
        let thumb_data_url = if item.kind == ClipKind::Image {
            self.data_url_for(item.thumb_path.as_deref())
                .or_else(|| self.data_url_for(item.blob_path.as_deref()))
        } else {
            None
        };

        Ok(Some(ClipDetail {
            item,
            text_content,
            thumb_data_url,
        }))
    }

    /// Full-size image as a data URL, loaded lazily when the user expands
    /// a preview (the list detail only carries the thumbnail).
    pub fn get_image_data_url(&self, id: &str) -> Result<Option<String>, StorageError> {
        let Some((item, _)) = self.get_by_id(id)? else {
            return Ok(None);
        };
        if item.kind != ClipKind::Image {
            return Ok(None);
        }
        Ok(self.data_url_for(item.blob_path.as_deref()))
    }

    fn data_url_for(&self, rel: Option<&str>) -> Option<String> {
        let rel = rel?;
        let bytes = fs::read(self.data_dir.join(rel)).ok()?;
        Some(format!("data:image/png;base64,{}", B64.encode(bytes)))
    }

    pub fn read_image_bytes(&self, item: &ClipItem) -> Result<Option<Vec<u8>>, StorageError> {
        let Some(rel) = item.blob_path.as_deref() else {
            return Ok(None);
        };
        let path = self.data_dir.join(rel);
        if path.exists() {
            Ok(Some(fs::read(path)?))
        } else {
            Ok(None)
        }
    }

    pub fn get_by_id(&self, id: &str) -> Result<Option<(ClipItem, Option<String>)>, StorageError> {
        let mut stmt = self.conn.prepare_cached(CLIP_SELECT_WITH_TEXT)?;
        let res = stmt
            .query_row(params![id], |r| {
                let item = row_to_clip_item(r)?;
                let text_content: Option<String> = r.get(22)?;
                Ok((item, text_content))
            })
            .optional()?;
        Ok(res)
    }

    /// Look up an active clip without depending on where it appears in the panel.
    pub fn id_by_hash(&self, hash: &str) -> Result<Option<String>, StorageError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM clips WHERE content_hash = ? AND deleted_at IS NULL",
                [hash],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Records that the user pasted/copied this item, so the list can float it
    /// to the top. Deliberately leaves `updated_at` alone: it is the
    /// conflict-resolution clock for synced pin/delete operations.
    pub fn mark_used(&self, id: &str) -> Result<bool, StorageError> {
        let updated = self.conn.execute(
            "UPDATE clips SET last_used_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
            params![id, Self::now_ms()],
        )?;
        Ok(updated > 0)
    }

    pub fn toggle_pin(
        &mut self,
        id: &str,
        device_id: &str,
        device_name: &str,
        queue_sync: bool,
    ) -> Result<Option<bool>, StorageError> {
        let tx = self.conn.transaction()?;
        let now = Self::now_ms();
        let changed: Option<(String, bool)> = tx
            .query_row(
                "UPDATE clips SET pinned = NOT pinned, updated_at = ?2
             WHERE id = ?1 AND deleted_at IS NULL RETURNING content_hash, pinned",
                params![id, now],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((content_hash, pinned)) = changed else {
            return Ok(None);
        };
        if queue_sync {
            Self::enqueue_op(
                &tx,
                device_id,
                device_name,
                now,
                SyncOp::SetPin {
                    content_hash,
                    pinned,
                    updated_at: now,
                },
                None,
            )?;
        }
        tx.commit()?;
        Ok(Some(pinned))
    }

    pub fn delete_item(
        &mut self,
        id: &str,
        device_id: &str,
        device_name: &str,
        queue_sync: bool,
    ) -> Result<bool, StorageError> {
        let tx = self.conn.transaction()?;
        let now = Self::now_ms();
        let content_hash = tx
            .query_row(
                "UPDATE clips SET deleted_at = ?2, updated_at = ?2
             WHERE id = ?1 AND deleted_at IS NULL RETURNING content_hash",
                params![id, now],
                |r| r.get(0),
            )
            .optional()?;
        let Some(content_hash) = content_hash else {
            return Ok(false);
        };
        if queue_sync {
            Self::enqueue_op(
                &tx,
                device_id,
                device_name,
                now,
                SyncOp::Delete {
                    content_hash,
                    deleted_at: now,
                },
                None,
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn clear_unpinned(
        &mut self,
        device_id: &str,
        device_name: &str,
        queue_sync: bool,
    ) -> Result<usize, StorageError> {
        let tx = self.conn.transaction()?;
        let now = Self::now_ms();
        let sql = "UPDATE clips SET deleted_at = ?1, updated_at = ?1
                   WHERE deleted_at IS NULL AND pinned = 0";
        let count = if queue_sync {
            let mut stmt = tx.prepare(&format!("{sql} RETURNING content_hash"))?;
            let mut count = 0;
            for hash in stmt.query_map([now], |r| r.get(0))? {
                Self::enqueue_op(
                    &tx,
                    device_id,
                    device_name,
                    now,
                    SyncOp::Delete {
                        content_hash: hash?,
                        deleted_at: now,
                    },
                    None,
                )?;
                count += 1;
            }
            count
        } else {
            tx.execute(sql, [now])?
        };
        tx.commit()?;
        Ok(count)
    }

    pub fn prune(
        &mut self,
        mode: RetentionMode,
        max_items: usize,
        max_days: u32,
    ) -> Result<usize, StorageError> {
        self.prune_at(mode, max_items, max_days, Self::now_ms())
    }

    /// Batched retention enforcement for the hot capture path: does nothing
    /// until the excess reaches 128 items (count modes) or an item is
    /// actually expired (days modes), then runs the exact `prune_at`.
    pub fn prune_batched(
        &mut self,
        mode: RetentionMode,
        max_items: usize,
        max_days: u32,
    ) -> Result<usize, StorageError> {
        let now = Self::now_ms();
        let mut needs = false;
        if matches!(mode, RetentionMode::Count | RetentionMode::Both) && max_items > 0 {
            let count = self
                .conn
                .prepare_cached("SELECT unpinned FROM clip_counts")?
                .query_row([], |r| r.get::<_, i64>(0))? as usize;
            needs |= count > max_items.saturating_add(128);
        }
        if matches!(mode, RetentionMode::Days | RetentionMode::Both) && max_days > 0 {
            let cutoff = now - i64::from(max_days) * 86_400_000;
            let expired: i64 = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM clips WHERE deleted_at IS NULL AND pinned = 0 AND last_copied_at < ?1)",
                params![cutoff],
                |r| r.get(0),
            )?;
            needs |= expired != 0;
        }
        if needs {
            self.prune_at(mode, max_items, max_days, now)
        } else {
            Ok(0)
        }
    }

    pub fn prune_at(
        &mut self,
        mode: RetentionMode,
        max_items: usize,
        max_days: u32,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut total_removed = 0usize;

        if matches!(mode, RetentionMode::Days | RetentionMode::Both) && max_days > 0 {
            let cutoff = now_ms - i64::from(max_days) * 86_400_000;
            let removed = tx.execute(
                r#"
                UPDATE clips SET deleted_at = ?1, updated_at = ?1
                WHERE deleted_at IS NULL AND pinned = 0 AND last_copied_at < ?2
                "#,
                params![now_ms, cutoff],
            )?;
            total_removed += removed;
        }

        if matches!(mode, RetentionMode::Count | RetentionMode::Both) && max_items > 0 {
            let count = tx.query_row("SELECT unpinned FROM clip_counts", [], |r| {
                r.get::<_, i64>(0)
            })? as usize;
            if count > max_items {
                let excess = (count - max_items) as i64;
                let removed = tx.execute(
                    r#"
                    UPDATE clips SET deleted_at = ?1, updated_at = ?1
                    WHERE id IN (
                        SELECT id FROM clips
                        WHERE deleted_at IS NULL AND pinned = 0
                        ORDER BY last_copied_at ASC
                        LIMIT ?2
                    )
                    "#,
                    params![now_ms, excess],
                )?;
                total_removed += removed;
            }
        }

        tx.commit()?;
        if total_removed >= 256 {
            self.cleanup_orphan_blobs()?;
        }

        Ok(total_removed)
    }

    pub fn cleanup_orphan_blobs(&self) -> Result<(), StorageError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT blob_path FROM clips WHERE deleted_at IS NULL AND blob_path IS NOT NULL
                 UNION ALL SELECT 'blobs/' || blob_hash || '.png' FROM pending_events WHERE blob_hash IS NOT NULL",
            )?;
        let live: std::collections::HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;

        for folder in ["blobs", "thumbs"] {
            let dir = self.data_dir.join(folder);
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        let blob_rel = format!("blobs/{name}");
                        if !live.contains(&blob_rel) {
                            let _ = fs::remove_file(path);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn pending_events(&self) -> Result<Vec<(String, String, Option<String>)>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT event_id, payload_json, blob_hash FROM pending_events ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn mark_event_sent(&self, event_id: &str) -> Result<(), StorageError> {
        self.conn.execute(
            "DELETE FROM pending_events WHERE event_id = ?1",
            params![event_id],
        )?;
        Ok(())
    }

    /// Returns the subset of `keys` already recorded as processed, using one
    /// query per 500-key chunk instead of one query per key.
    pub fn seen_remote_keys(
        &self,
        keys: &[String],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        let mut seen = std::collections::HashSet::new();
        for chunk in keys.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT object_key FROM seen_remote_events WHERE object_key IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                seen.insert(row?);
            }
        }
        Ok(seen)
    }

    pub fn mark_remote_event_seen(&self, object_key: &str) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO seen_remote_events (object_key, processed_at) VALUES (?1, ?2)",
            params![object_key, Self::now_ms()],
        )?;
        Ok(())
    }

    pub fn has_blob(&self, blob_hash: &str) -> bool {
        self.blobs_dir.join(format!("{blob_hash}.png")).exists()
    }

    pub fn read_blob(&self, blob_hash: &str) -> Result<Vec<u8>, StorageError> {
        Ok(fs::read(self.blobs_dir.join(format!("{blob_hash}.png")))?)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StorageError> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM sync_state WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO sync_state (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn stats(&self) -> Result<(usize, usize), StorageError> {
        Ok(self
            .conn
            .prepare_cached("SELECT total, (SELECT COUNT(*) FROM pending_events) FROM clip_counts")?
            .query_row([], |r| {
                Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)? as usize))
            })?)
    }

    fn enqueue_op(
        conn: &Connection,
        device_id: &str,
        device_name: &str,
        created_at: i64,
        op: SyncOp,
        blob_hash: Option<&str>,
    ) -> Result<(), StorageError> {
        let evt = SyncEvent {
            event_id: Ulid::new().to_string(),
            device_id: device_id.to_string(),
            device_name: device_name.to_string(),
            created_at,
            op,
        };
        let json = serde_json::to_string(&evt)?;
        conn.prepare_cached(
            "INSERT INTO pending_events (event_id, created_at, payload_json, blob_hash) VALUES (?1, ?2, ?3, ?4)",
        )?.execute(params![evt.event_id, evt.created_at, json, blob_hash])?;
        Ok(())
    }

    fn store_image_blob(
        &self,
        hash: &str,
        png_bytes: &[u8],
    ) -> Result<(u32, u32, String, String), StorageError> {
        let blob_rel = format!("blobs/{hash}.png");
        let thumb_rel = format!("thumbs/{hash}.png");
        let blob_abs = self.data_dir.join(&blob_rel);
        let thumb_abs = self.data_dir.join(&thumb_rel);

        if blob_abs.exists() && thumb_abs.exists() {
            // Duplicate capture: read only the PNG header for dimensions
            // instead of fully decoding and re-encoding a thumbnail.
            let (w, h) = ImageReader::new(Cursor::new(png_bytes))
                .with_guessed_format()?
                .into_dimensions()?;
            return Ok((w, h, blob_rel, thumb_rel));
        }

        let img = image::load_from_memory(png_bytes)?;
        let (w, h) = (img.width(), img.height());

        if !blob_abs.exists() {
            fs::write(&blob_abs, png_bytes)?;
        }
        if !thumb_abs.exists() {
            let thumb = img.thumbnail(320, 320);
            let mut buf = Cursor::new(Vec::new());
            thumb.write_to(&mut buf, ImageFormat::Png)?;
            fs::write(&thumb_abs, buf.into_inner())?;
        }
        Ok((w, h, blob_rel, thumb_rel))
    }

    fn upsert_record(conn: &Connection, p: UpsertParams<'_>) -> Result<ClipItem, StorageError> {
        let integer = |value| {
            i64::try_from(value).map_err(|_| {
                StorageError::InvalidInput("clip counter exceeds SQLite integer range".into())
            })
        };
        let mut stmt = conn.prepare_cached(
            r#"
            INSERT INTO clips (
                id, content_hash, kind, title, preview_text, text_content, color_css,
                source_app, source_device, char_count, word_count, image_width, image_height,
                byte_size, copy_count, pinned, first_copied_at, last_copied_at, updated_at,
                blob_path, thumb_path
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18, ?19,
                ?20, ?21
            )
            ON CONFLICT(content_hash) DO UPDATE SET
                kind = excluded.kind, title = excluded.title, preview_text = excluded.preview_text,
                text_content = COALESCE(excluded.text_content, clips.text_content),
                color_css = excluded.color_css,
                source_app = COALESCE(excluded.source_app, clips.source_app),
                source_device = excluded.source_device,
                copy_count = CASE WHEN ?22 THEN MAX(clips.copy_count, excluded.copy_count)
                                  ELSE clips.copy_count + excluded.copy_count END,
                pinned = MAX(clips.pinned, excluded.pinned),
                first_copied_at = MIN(clips.first_copied_at, excluded.first_copied_at),
                last_copied_at = MAX(clips.last_copied_at, excluded.last_copied_at),
                updated_at = excluded.updated_at, last_used_at = NULL, deleted_at = NULL,
                blob_path = COALESCE(excluded.blob_path, clips.blob_path),
                thumb_path = COALESCE(excluded.thumb_path, clips.thumb_path)
            RETURNING id, content_hash, kind, title, preview_text, color_css,
                      source_app, source_device, char_count, word_count, image_width,
                      image_height, byte_size, copy_count, pinned, first_copied_at,
                      last_copied_at, updated_at, last_used_at, deleted_at, thumb_path, blob_path
            "#,
        )?;
        Ok(stmt.query_row(
            params![
                Ulid::new().to_string(),
                p.content_hash,
                p.kind.as_str(),
                p.title,
                p.preview_text,
                p.text_content,
                p.color_css,
                p.source_app,
                p.source_device,
                p.char_count.map(integer).transpose()?,
                p.word_count.map(integer).transpose()?,
                p.image_width,
                p.image_height,
                integer(p.byte_size)?,
                integer(p.copy_count_delta)?,
                p.pinned,
                p.first_copied_at,
                p.last_copied_at,
                p.updated_at,
                p.blob_path,
                p.thumb_path,
                p.is_remote,
            ],
            row_to_clip_item,
        )?)
    }
}

struct UpsertParams<'a> {
    content_hash: &'a str,
    kind: ClipKind,
    title: &'a str,
    preview_text: Option<&'a str>,
    text_content: Option<&'a str>,
    color_css: Option<&'a str>,
    source_app: Option<&'a str>,
    source_device: &'a str,
    char_count: Option<u64>,
    word_count: Option<u64>,
    image_width: Option<u32>,
    image_height: Option<u32>,
    byte_size: u64,
    copy_count_delta: u64,
    pinned: bool,
    first_copied_at: i64,
    last_copied_at: i64,
    updated_at: i64,
    blob_path: Option<&'a str>,
    thumb_path: Option<&'a str>,
    is_remote: bool,
}

fn row_to_clip_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<ClipItem> {
    let kind_str: String = r.get(2)?;
    Ok(ClipItem {
        id: r.get(0)?,
        content_hash: r.get(1)?,
        kind: ClipKind::from_db(&kind_str),
        title: r.get(3)?,
        preview_text: r.get(4)?,
        color_css: r.get(5)?,
        source_app: r.get(6)?,
        source_device: r.get(7)?,
        char_count: r.get::<_, Option<i64>>(8)?.map(|v| v as u64),
        word_count: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
        image_width: r.get::<_, Option<i64>>(10)?.map(|v| v as u32),
        image_height: r.get::<_, Option<i64>>(11)?.map(|v| v as u32),
        byte_size: r.get::<_, i64>(12)? as u64,
        copy_count: r.get::<_, i64>(13)? as u64,
        pinned: r.get::<_, i64>(14)? != 0,
        first_copied_at: r.get(15)?,
        last_copied_at: r.get(16)?,
        updated_at: r.get(17)?,
        last_used_at: r.get(18)?,
        deleted_at: r.get(19)?,
        thumb_path: r.get(20)?,
        blob_path: r.get(21)?,
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Converts arbitrary user input into safe FTS5 MATCH queries using quoted prefix terms.
/// Returns (any-column match, title/text_content-only match); callers rank
/// content hits above rows that only matched via source_app.
fn build_fts_queries(raw: &str) -> Option<(String, String)> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter_map(|part| {
            let cleaned: String = part
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            }
        })
        .collect();
    if tokens.is_empty() {
        None
    } else {
        let joined = tokens
            .iter()
            .map(|t| format!("\"{t}\"*"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let content = format!("{{title text_content}} : ({joined})");
        Some((joined, content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("klip-test-{label}-{}", Ulid::new()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stores_dedups_searches_and_applies_remote_events() {
        let dir = temp_dir("storage");
        let mut store = ClipStore::open(&dir).unwrap();

        let item1 = store
            .capture_local(
                NewClipInput {
                    kind: ClipKind::Text,
                    text: Some("https://developers.cloudflare.com/r2/".into()),
                    png_bytes: None,
                    source_app: Some("Zen".into()),
                    copied_at_ms: Some(1000),
                    pinned: false,
                    copy_count: None,
                },
                "dev1",
                "mac",
                true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(item1.kind, ClipKind::Link);
        assert_eq!(item1.copy_count, 1);

        // Dedup same content bumps copy_count
        let item2 = store
            .capture_local(
                NewClipInput {
                    kind: ClipKind::Text,
                    text: Some("https://developers.cloudflare.com/r2/".into()),
                    png_bytes: None,
                    source_app: Some("Ghostty".into()),
                    copied_at_ms: Some(2000),
                    pinned: false,
                    copy_count: None,
                },
                "dev1",
                "mac",
                true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(item1.id, item2.id);
        assert_eq!(item2.copy_count, 2);

        let hits = store
            .query_items(&ClipQuery {
                search: Some("cloudflare r2".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, item1.id);

        assert!(
            store
                .toggle_pin(&item1.id, "dev1", "mac", true)
                .unwrap()
                .unwrap()
        );
        let cleared = store.clear_unpinned("dev1", "mac", true).unwrap();
        assert_eq!(cleared, 0);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn search_ranks_content_matches_above_source_app_matches() {
        let dir = temp_dir("search-tier");
        let mut store = ClipStore::open(&dir).unwrap();

        let capture = |store: &mut ClipStore, text: &str, app: &str, ts: i64| {
            store
                .capture_local(
                    NewClipInput {
                        kind: ClipKind::Text,
                        text: Some(text.into()),
                        png_bytes: None,
                        source_app: Some(app.into()),
                        copied_at_ms: Some(ts),
                        pinned: false,
                        copy_count: None,
                    },
                    "dev1",
                    "mac",
                    false,
                )
                .unwrap()
                .unwrap()
                .id
        };

        // Content hit, older than the source-only hit below.
        let content = capture(&mut store, "discussing tern in depth", "Other", 1_000);
        let source_only = capture(&mut store, "unrelated note", "Tern", 3_000);
        let _unrelated = capture(&mut store, "nothing relevant", "Ghostty", 4_000);

        let hits = store
            .query_items(&ClipQuery {
                search: Some("Tern".into()),
                ..Default::default()
            })
            .unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, [content.as_str(), source_only.as_str()]);

        // Content still wins the first page even when the source-only hit is pinned.
        assert!(
            store
                .toggle_pin(&source_only, "dev1", "mac", false)
                .unwrap()
                .unwrap()
        );
        for (offset, expected) in [(0, &content), (1, &source_only)] {
            let page = store
                .query_items(&ClipQuery {
                    search: Some("tern".into()),
                    kind: Some(ClipKind::Text),
                    limit: Some(1),
                    offset: Some(offset),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(page.len(), 1);
            assert_eq!(&page[0].id, expected);
        }
        let pinned = store
            .query_items(&ClipQuery {
                search: Some("tern".into()),
                kind: Some(ClipKind::Text),
                pinned_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].id, source_only);

        // Multi-token: every token must match within title/text_content for the
        // content tier; "world" only via source_app ranks below despite being newer.
        let both_content = capture(&mut store, "tern world tour", "Other", 500);
        let split_hit = capture(&mut store, "tern stuff", "WorldApp", 2_000);
        let hits = store
            .query_items(&ClipQuery {
                search: Some("tern world".into()),
                ..Default::default()
            })
            .unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, [both_content.as_str(), split_hit.as_str()]);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn mark_used_floats_items_to_top() {
        let dir = temp_dir("usage");
        let mut store = ClipStore::open(&dir).unwrap();
        let mut ids = Vec::new();
        for (text, ts) in [("alpha", 1_000), ("beta", 2_000), ("gamma", 3_000)] {
            ids.push(
                store
                    .capture_local(
                        NewClipInput {
                            kind: ClipKind::Text,
                            text: Some(text.into()),
                            png_bytes: None,
                            source_app: None,
                            copied_at_ms: Some(ts),
                            pinned: false,
                            copy_count: None,
                        },
                        "dev1",
                        "mac",
                        false,
                    )
                    .unwrap()
                    .unwrap()
                    .id,
            );
        }

        let ordered = store.query_items(&ClipQuery::default()).unwrap();
        assert_eq!(ordered[0].title, "gamma");

        assert!(store.mark_used(&ids[0]).unwrap());
        let ordered = store.query_items(&ClipQuery::default()).unwrap();
        assert_eq!(ordered[0].title, "alpha");
        assert!(ordered[0].last_used_at.is_some());

        // Sequential paste walks the same order one row at a time.
        let second = store
            .query_items(&ClipQuery {
                limit: Some(1),
                offset: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].title, "gamma");

        // A fresh copy of the same content is a new copy, so usage recency resets.
        store
            .capture_local(
                NewClipInput {
                    kind: ClipKind::Text,
                    text: Some("alpha".into()),
                    png_bytes: None,
                    source_app: None,
                    copied_at_ms: Some(4_000),
                    pinned: false,
                    copy_count: None,
                },
                "dev1",
                "mac",
                false,
            )
            .unwrap();
        let refreshed = store.get_by_id(&ids[0]).unwrap().unwrap().0;
        assert!(refreshed.last_used_at.is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn prunes_by_count_days_and_both() {
        let dir = temp_dir("retention");
        let mut store = ClipStore::open(&dir).unwrap();
        let day_ms = 86_400_000i64;
        let now = 100 * day_ms;

        // 3 unpinned items: ages 40d, 10d, 1d; plus 1 pinned at 60d
        for (idx, age_days, pinned) in
            [(1, 40, false), (2, 10, false), (3, 1, false), (4, 60, true)]
        {
            store
                .capture_local(
                    NewClipInput {
                        kind: ClipKind::Text,
                        text: Some(format!("clip-{idx}")),
                        png_bytes: None,
                        source_app: None,
                        copied_at_ms: Some(now - age_days * day_ms),
                        pinned,
                        copy_count: None,
                    },
                    "dev1",
                    "mac",
                    false,
                )
                .unwrap();
        }

        // Unlimited keeps all 4
        assert_eq!(
            store.prune_at(RetentionMode::Unlimited, 1, 1, now).unwrap(),
            0
        );

        // Both(max_items=1, max_days=30):
        // - Days=30 deletes 40d (age 40 > 30), keeps 10d & 1d & pinned 60d
        // - Count=1 then trims oldest unpinned (10d), leaving 1d + pinned 60d
        let removed = store.prune_at(RetentionMode::Both, 1, 30, now).unwrap();
        assert_eq!(removed, 2);

        let remaining = store.query_items(&ClipQuery::default()).unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().any(|i| i.pinned && i.title == "clip-4"));
        assert!(remaining.iter().any(|i| !i.pinned && i.title == "clip-3"));

        let _ = fs::remove_dir_all(dir);
    }

    fn sample_png(w: u32, h: u32) -> Vec<u8> {
        let mut buf: image::ImageBuffer<image::Rgb<u8>, Vec<u8>> = image::ImageBuffer::new(w, h);
        for (x, y, p) in buf.enumerate_pixels_mut() {
            *p = image::Rgb([
                ((x * 31 + y * 17) % 251) as u8,
                ((x * 7 + y * 41) % 241) as u8,
                ((x * x + y * 3) % 239) as u8,
            ]);
        }
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(buf)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn capture_image(store: &mut ClipStore, png: Vec<u8>, ts: i64) -> ClipItem {
        store
            .capture_local(
                NewClipInput {
                    kind: ClipKind::Image,
                    text: None,
                    png_bytes: Some(png),
                    source_app: None,
                    copied_at_ms: Some(ts),
                    pinned: false,
                    copy_count: None,
                },
                "dev1",
                "mac",
                false,
            )
            .unwrap()
            .unwrap()
    }

    #[test]
    fn image_detail_uses_thumbnail_and_full_image_on_demand() {
        let dir = temp_dir("image-detail");
        let mut store = ClipStore::open(&dir).unwrap();
        let png = sample_png(800, 600);
        let item = capture_image(&mut store, png.clone(), 1_000);

        // Duplicate capture hits the existing-blob fast path and dedups.
        let again = capture_image(&mut store, png.clone(), 2_000);
        assert_eq!(again.id, item.id);
        assert_eq!(again.copy_count, 2);

        let detail = store.get_detail(&item.id).unwrap().unwrap();
        let thumb = detail
            .thumb_data_url
            .expect("image detail carries a thumbnail");
        assert!(thumb.starts_with("data:image/png;base64,"));

        let full = store
            .get_image_data_url(&item.id)
            .unwrap()
            .expect("full image data url");
        assert!(full.starts_with("data:image/png;base64,"));
        assert!(
            thumb.len() < full.len(),
            "thumbnail ({} bytes) must be far smaller than full image ({} bytes)",
            thumb.len(),
            full.len()
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn prune_batched_waits_for_batch_then_prunes_exactly() {
        let dir = temp_dir("prune-batched");
        let mut store = ClipStore::open(&dir).unwrap();
        let capture = |store: &mut ClipStore, i: i64| {
            store
                .capture_local(
                    text_input_for_test(format!("clip-{i}"), 1_000_000 + i),
                    "dev1",
                    "mac",
                    false,
                )
                .unwrap()
                .unwrap();
        };
        for i in 0..200 {
            capture(&mut store, i);
        }
        // Excess (100) below the 128 batch: batched prune is a no-op.
        assert_eq!(
            store.prune_batched(RetentionMode::Count, 100, 0).unwrap(),
            0
        );
        // Excess (140) past the batch: exact prune down to the limit.
        for i in 200..240 {
            capture(&mut store, i);
        }
        assert_eq!(
            store.prune_batched(RetentionMode::Count, 100, 0).unwrap(),
            140
        );
        let remaining = store
            .query_items(&ClipQuery {
                limit: Some(500),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(remaining.len(), 100);

        let _ = fs::remove_dir_all(dir);
    }

    fn text_input_for_test(text: String, ts: i64) -> NewClipInput {
        NewClipInput {
            kind: ClipKind::Text,
            text: Some(text),
            png_bytes: None,
            source_app: None,
            copied_at_ms: Some(ts),
            pinned: false,
            copy_count: None,
        }
    }

    #[test]
    fn migrates_legacy_history_and_repairs_missing_search_rows_once() {
        let dir = temp_dir("migrate");
        let mut store = ClipStore::open(&dir).unwrap();
        let item = store
            .capture_local(
                text_input_for_test("Migration sample".into(), 100),
                "dev",
                "mac",
                true,
            )
            .unwrap()
            .unwrap();
        // Simulate a database from before usage tracking, with a missing FTS entry.
        store.conn.execute_batch(
            "DROP TRIGGER clips_search_insert;
             DROP TRIGGER clips_search_update;
             DROP INDEX idx_clips_effective;
             DROP INDEX idx_clips_kind_effective;
             DROP INDEX idx_clips_search_id;
             DROP TRIGGER clips_count_insert;
             DROP TRIGGER clips_count_update;
             DROP TRIGGER clips_delete;
             ALTER TABLE clips DROP COLUMN search_id;
             ALTER TABLE clips DROP COLUMN last_used_at;
             DROP TABLE clip_counts;
             DROP TABLE clip_search;
             CREATE VIRTUAL TABLE clips_fts USING fts5(clip_id UNINDEXED, title, text_content, source_app);"
        ).unwrap();
        drop(store);

        for _ in 0..2 {
            let store = ClipStore::open(&dir).unwrap();
            assert_eq!(store.stats().unwrap(), (1, 1));
            let found = store
                .query_items(&ClipQuery {
                    search: Some("mig".into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].id, item.id);
            assert_eq!(
                store.get_by_id(&item.id).unwrap().unwrap().1.as_deref(),
                Some("Migration sample")
            );
            store.conn.execute_batch("VACUUM").unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn search_follows_source_changes_deletes_and_recapture() {
        let dir = temp_dir("search-updates");
        let mut store = ClipStore::open(&dir).unwrap();
        let capture = |s: &mut ClipStore, ts, source: Option<&str>| {
            let mut input = text_input_for_test("the same text".into(), ts);
            input.source_app = source.map(str::to_owned);
            s.capture_local(input, "dev", "mac", false)
                .unwrap()
                .unwrap()
        };
        let hits = |term: &str| ClipQuery {
            search: Some(term.into()),
            ..Default::default()
        };
        let first = capture(&mut store, 100, Some("Editor"));
        let changes = store.conn.total_changes();
        capture(&mut store, 200, None);
        // Updating the copy count alone must not rewrite the search document.
        assert_eq!(store.conn.total_changes() - changes, 1);
        assert_eq!(store.query_items(&hits("edit")).unwrap().len(), 1);
        capture(&mut store, 300, Some("Browser"));
        assert!(store.query_items(&hits("edit")).unwrap().is_empty());
        assert_eq!(store.query_items(&hits("brow")).unwrap().len(), 1);
        let delete = SyncEvent {
            event_id: "d".into(),
            device_id: "other".into(),
            device_name: "win".into(),
            created_at: 400,
            op: SyncOp::Delete {
                content_hash: first.content_hash.clone(),
                deleted_at: 400,
            },
        };
        store.apply_remote_event(&delete, None).unwrap();
        assert!(store.id_by_hash(&first.content_hash).unwrap().is_none());
        let docs: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM clip_search", [], |r| r.get(0))
            .unwrap();
        assert_eq!(docs, 0);
        let again = capture(&mut store, 500, None);
        assert_eq!(again.id, first.id);
        assert_eq!(store.query_items(&hits("brow")).unwrap().len(), 1);
        assert_eq!(
            store.id_by_hash(&first.content_hash).unwrap(),
            Some(first.id)
        );
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn counts_track_pin_delete_and_restore_across_connections() {
        let dir = temp_dir("counts");
        let mut writer = ClipStore::open(&dir).unwrap();
        let reader = ClipStore::open(&dir).unwrap();
        let check = |total: usize, unpinned: i64| {
            assert_eq!(reader.stats().unwrap(), (total, 0));
            let available: i64 = reader
                .conn
                .query_row("SELECT unpinned FROM clip_counts", [], |row| row.get(0))
                .unwrap();
            assert_eq!(available, unpinned);
        };
        let input = text_input_for_test("example".into(), 100);
        let item = writer
            .capture_local(input.clone(), "dev", "mac", false)
            .unwrap()
            .unwrap();
        check(1, 1);
        writer.toggle_pin(&item.id, "dev", "mac", false).unwrap();
        check(1, 0);
        writer.delete_item(&item.id, "dev", "mac", false).unwrap();
        check(0, 0);
        writer.capture_local(input, "dev", "mac", false).unwrap();
        check(1, 0);
        writer.toggle_pin(&item.id, "dev", "mac", false).unwrap();
        check(1, 1);
        writer.clear_unpinned("dev", "mac", false).unwrap();
        check(0, 0);
        drop(writer);
        drop(reader);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_outbox_writes_roll_back_history_and_search() {
        let dir = temp_dir("outbox-rollback");
        let mut store = ClipStore::open(&dir).unwrap();
        let input = text_input_for_test("atomic updates".into(), 100);
        let id = store
            .capture_local(input.clone(), "dev", "mac", false)
            .unwrap()
            .unwrap()
            .id;
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_outbox BEFORE INSERT ON pending_events
             BEGIN SELECT RAISE(ABORT, 'outbox unavailable'); END;",
            )
            .unwrap();
        assert!(store.capture_local(input, "dev", "mac", true).is_err());
        assert!(store.toggle_pin(&id, "dev", "mac", true).is_err());
        assert!(store.delete_item(&id, "dev", "mac", true).is_err());
        assert!(store.clear_unpinned("dev", "mac", true).is_err());
        let hits = store
            .query_items(&ClipQuery {
                search: Some("atomic".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].copy_count, 1);
        assert!(!hits[0].pinned);
        assert_eq!(store.stats().unwrap(), (1, 0));
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cleanup_preserves_images_until_upload_is_acknowledged() {
        let dir = temp_dir("outbox-blobs");
        let mut store = ClipStore::open(&dir).unwrap();
        let mut input = text_input_for_test(String::new(), 100);
        input.kind = ClipKind::Image;
        input.text = None;
        input.png_bytes = Some(sample_png(4, 4));
        let item = store
            .capture_local(input, "dev", "mac", true)
            .unwrap()
            .unwrap();
        assert_eq!(store.clear_unpinned("dev", "mac", true).unwrap(), 1);
        store.cleanup_orphan_blobs().unwrap();
        assert!(store.has_blob(&item.content_hash));
        let pending = store.pending_events().unwrap();
        assert_eq!(pending.len(), 2);
        store.mark_event_sent(&pending[0].0).unwrap();
        store.cleanup_orphan_blobs().unwrap();
        assert!(!store.has_blob(&item.content_hash));
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn seen_remote_keys_batches_lookups() {
        let dir = temp_dir("seen-batch");
        let store = ClipStore::open(&dir).unwrap();
        store.mark_remote_event_seen("events/dev2/a.enc").unwrap();
        store.mark_remote_event_seen("events/dev2/b.enc").unwrap();
        let seen = store
            .seen_remote_keys(&[
                "events/dev2/a.enc".to_string(),
                "events/dev2/b.enc".to_string(),
                "events/dev2/c.enc".to_string(),
            ])
            .unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.contains("events/dev2/a.enc"));
        assert!(!seen.contains("events/dev2/c.enc"));
        assert!(store.seen_remote_keys(&[]).unwrap().is_empty());

        let _ = fs::remove_dir_all(dir);
    }
}

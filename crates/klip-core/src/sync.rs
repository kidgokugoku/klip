use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use reqwest::{blocking::Client, header};
use rusty_s3::{
    Bucket, Credentials, S3Action, UrlStyle,
    actions::{ListObjectsV2, ListObjectsV2Response},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::config::SyncConfig;
use crate::crypto::{self, CryptoError};
use crate::model::{ClipKind, SyncEvent, SyncOp, SyncReport};
use crate::storage::{ClipStore, StorageError, sha256_hex};

const PROTOCOL_VERSION: u8 = 2;
const MAX_BATCH_EVENTS: usize = 128;
const LEGACY_RECONCILE_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Serialize, Deserialize)]
struct StreamHead {
    version: u8,
    device_id: String,
    seq: u64,
    batch_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct EventBatch {
    version: u8,
    device_id: String,
    seq: u64,
    events: Vec<SyncEvent>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedHead {
    etag: String,
    seq: u64,
    batch_sha256: String,
}

struct ListedObject {
    key: String,
    etag: Option<String>,
}

struct HeadObject {
    head: StreamHead,
    etag: Option<String>,
}

enum ConditionalWrite {
    Committed(Option<String>),
    PreconditionFailed,
}

fn protocol(message: impl Into<String>) -> SyncError {
    SyncError::Protocol(message.into())
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn check_device(device: &str) -> Result<(), SyncError> {
    if !valid_component(device) {
        return Err(protocol("invalid stream device ID"));
    }
    Ok(())
}

fn check_event(event: &SyncEvent, device: &str) -> Result<(), SyncError> {
    if event.device_id != device || !valid_component(&event.event_id) {
        return Err(protocol("invalid event identity in stream"));
    }
    if let SyncOp::Upsert {
        kind: ClipKind::Image,
        content_hash,
        blob_hash,
        ..
    } = &event.op
    {
        let hash = blob_hash
            .as_deref()
            .ok_or_else(|| protocol("image event has no blob hash"))?;
        if !valid_hash(hash) || hash != content_hash {
            return Err(protocol("invalid image blob hash"));
        }
    }
    Ok(())
}

fn check_head(head: &StreamHead, device: &str) -> Result<(), SyncError> {
    if head.version != PROTOCOL_VERSION
        || head.device_id != device
        || head.seq == 0
        || head.seq > i64::MAX as u64
        || !valid_hash(&head.batch_sha256)
    {
        return Err(protocol("invalid committed stream head"));
    }
    Ok(())
}

fn check_batch(batch: &EventBatch, device: &str, seq: u64) -> Result<(), SyncError> {
    if batch.version != PROTOCOL_VERSION
        || batch.device_id != device
        || batch.seq != seq
        || seq == 0
        || seq > i64::MAX as u64
        || batch.events.is_empty()
        || batch.events.len() > MAX_BATCH_EVENTS
    {
        return Err(protocol("invalid stream batch"));
    }
    let mut ids = HashSet::new();
    for event in &batch.events {
        check_event(event, device)?;
        if !ids.insert(&event.event_id) {
            return Err(protocol("duplicate event in stream batch"));
        }
    }
    Ok(())
}

fn merge_latest(newest: &mut Option<(i64, String)>, candidate: Option<(i64, String)>) {
    if let Some(candidate) = candidate
        && newest.as_ref().is_none_or(|old| candidate.0 >= old.0)
    {
        *newest = Some(candidate);
    }
}

#[derive(Debug, Error)]
pub enum SyncError {
    #[error("sync is not configured")]
    NotConfigured,
    #[error("invalid endpoint url: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("s3 config error: {0}")]
    Bucket(#[from] rusty_s3::BucketError),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("s3 response status {status}: {body}")]
    RemoteStatus { status: u16, body: String },
    #[error("xml parse error: {0}")]
    Xml(String),
    #[error("crypto error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("sync operation failed: {0}")]
    Worker(String),
    #[error("invalid sync protocol state: {0}")]
    Protocol(String),
}

pub struct S3SyncClient {
    bucket: Bucket,
    credentials: Credentials,
    http: Client,
    prefix: String,
    key: [u8; 32],
    vault_scope: String,
}

impl S3SyncClient {
    pub fn from_config(cfg: &SyncConfig, passphrase: Option<&str>) -> Result<Self, SyncError> {
        let key = match (passphrase, cfg.derived_key_b64.as_deref()) {
            (Some(pw), _) => {
                let salt = crypto::decode_salt(&cfg.salt_b64)?;
                crypto::derive_key(pw, &salt)?
            }
            (None, Some(b64)) => crypto::decode_key(b64)?,
            (None, None) => {
                return Err(CryptoError::InvalidKey(
                    "passphrase or cached derived key required".into(),
                )
                .into());
            }
        };

        let endpoint: Url = cfg.endpoint.trim().parse()?;
        let prefix = cfg.prefix.trim_matches('/').to_string();
        // Scope local watermarks and reserved batches to the actual vault, not
        // merely the object prefix (the same prefix may exist in many buckets).
        let vault_scope = sha256_hex(&serde_json::to_vec(&(
            "klip-sync-v2",
            endpoint.as_str(),
            &cfg.bucket,
            &prefix,
            &key,
        ))?);
        let bucket = Bucket::new(
            endpoint,
            UrlStyle::Path,
            cfg.bucket.clone(),
            cfg.region.clone(),
        )?;
        let credentials =
            Credentials::new(cfg.access_key_id.clone(), cfg.secret_access_key.clone());
        let http = Client::builder().timeout(Duration::from_secs(30)).build()?;

        Ok(Self {
            bucket,
            credentials,
            http,
            prefix,
            key,
            vault_scope,
        })
    }

    fn scoped_key(&self, rel: &str) -> String {
        let clean = rel.trim_start_matches('/');
        if self.prefix.is_empty() {
            clean.to_string()
        } else {
            format!("{}/{}", self.prefix, clean)
        }
    }

    fn head_key(&self, device: &str) -> String {
        self.scoped_key(&format!("v2/heads/{device}.enc"))
    }

    fn batch_key(&self, device: &str, seq: u64) -> String {
        self.scoped_key(&format!("v2/streams/{device}/{seq:020}.enc"))
    }

    /// Canonical identity independent of the carrier (v1 event or v2 batch).
    fn event_key(&self, device: &str, event_id: &str) -> String {
        self.scoped_key(&format!("events/{device}/{event_id}.enc"))
    }

    pub fn sync_now(
        &self,
        store: &Mutex<ClipStore>,
        local_device_id: &str,
    ) -> Result<SyncReport, SyncError> {
        check_device(local_device_id)?;
        let _process_guard = crate::sync_lock::acquire(store)?;
        let scope = format!("{}:{}", self.vault_scope, local_device_id);
        let mut report = SyncReport {
            synced_at: ClipStore::now_ms(),
            ..Default::default()
        };
        let mut newest = None;

        // Only short DB phases acquire the store mutex. The process lock
        // serializes publishers and receivers sharing the same local database
        // (desktop + CLI), without blocking clipboard capture during HTTP.
        self.push_batches(store, &scope, local_device_id, &mut report)?;

        // Read old events at migration and periodically for stragglers, never
        // write v1 events from v2. All devices should be upgraded together.
        self.reconcile_legacy(store, &scope, local_device_id, &mut report, &mut newest)?;
        self.pull_batches(store, &scope, local_device_id, &mut report, &mut newest)?;
        report.latest_remote_hash = newest.map(|(_, hash)| hash);
        lock_store(store)?.set_meta("last_synced_at", &report.synced_at.to_string())?;
        Ok(report)
    }

    fn push_batches(
        &self,
        store: &Mutex<ClipStore>,
        scope: &str,
        device: &str,
        report: &mut SyncReport,
    ) -> Result<(), SyncError> {
        let (_, mut remaining) = lock_store(store)?.stats()?;
        if remaining == 0 {
            return Ok(());
        }
        let head_key = self.head_key(device);
        let mut current = self.read_head(device)?;
        while remaining > 0 {
            let committed = current.as_ref().map_or(0, |h| h.head.seq);
            let Some(reserved) =
                lock_store(store)?.prepare_outgoing_batch(scope, committed, MAX_BATCH_EVENTS)?
            else {
                break;
            };
            let seq = reserved.seq;
            let event_count = reserved.events.len();
            if reserved.event_ids.len() != event_count
                || !reserved
                    .events
                    .iter()
                    .zip(&reserved.event_ids)
                    .all(|(event, id)| &event.event_id == id)
            {
                return Err(protocol("reserved outbox event IDs disagree"));
            }
            let batch = EventBatch {
                version: PROTOCOL_VERSION,
                device_id: device.to_owned(),
                seq,
                events: reserved.events,
            };
            check_batch(&batch, device, seq)?;
            let payload = serde_json::to_vec(&batch)?;
            let digest = sha256_hex(&payload);
            let batch_key = self.batch_key(device, seq);

            if committed == seq {
                // The previous HEAD write may have committed despite a lost
                // response or crash before the local acknowledgement. Never
                // acknowledge solely because the sequence number matches.
                let head = &current.as_ref().expect("matching nonzero sequence").head;
                if head.batch_sha256 != digest || self.get_decrypted(&batch_key)? != payload {
                    return Err(protocol(
                        "committed batch does not match reserved local outbox",
                    ));
                }
            } else {
                if committed.checked_add(1) != Some(seq) {
                    return Err(protocol("local outbox sequence and remote head disagree"));
                }
                let hashes: Vec<&str> = batch
                    .events
                    .iter()
                    .filter_map(|evt| match &evt.op {
                        SyncOp::Upsert {
                            kind: ClipKind::Image,
                            blob_hash: Some(hash),
                            ..
                        } => Some(hash.as_str()),
                        _ => None,
                    })
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                // Blob presence is necessary before publishing any batch that
                // references it. Failed blob or batch publication leaves the
                // reserved batch and every pending event unchanged.
                for result in parallel_map(&hashes, |hash| self.ensure_blob(store, hash)) {
                    report.uploaded_blobs += usize::from(result?);
                }
                match self.put_conditional(&batch_key, &payload, None)? {
                    ConditionalWrite::Committed(_) => {}
                    ConditionalWrite::PreconditionFailed => {
                        if self.get_decrypted(&batch_key)? != payload {
                            return Err(protocol(
                                "immutable batch object already exists with different content",
                            ));
                        }
                    }
                }
                let head = StreamHead {
                    version: PROTOCOL_VERSION,
                    device_id: device.to_owned(),
                    seq,
                    batch_sha256: digest,
                };
                let prior_etag = match current.as_ref() {
                    Some(h) => Some(
                        h.etag
                            .as_deref()
                            .ok_or_else(|| protocol("remote head is missing its ETag"))?,
                    ),
                    None => None,
                };
                match self.put_conditional(&head_key, &serde_json::to_vec(&head)?, prior_etag)? {
                    ConditionalWrite::Committed(etag) => {
                        current = Some(HeadObject { head, etag });
                    }
                    ConditionalWrite::PreconditionFailed => {
                        // Never overwrite another publisher's head. If the
                        // committed head is exactly our batch it is safe to ack.
                        let actual = self
                            .read_head(device)?
                            .ok_or_else(|| protocol("stream head CAS failed and head is absent"))?;
                        if actual.head.seq != seq
                            || actual.head.batch_sha256 != head.batch_sha256
                            || self.get_decrypted(&batch_key)? != payload
                        {
                            return Err(protocol("stream head changed during publication"));
                        }
                        current = Some(actual);
                    }
                }
            }
            lock_store(store)?.ack_outgoing_batch(scope, seq)?;
            report.uploaded_events += event_count;
            remaining = remaining.saturating_sub(event_count);

            // Normally PUT returns an ETag, but read back before another CAS
            // if an S3-compatible server does not send it in the response.
            if remaining > 0 && current.as_ref().is_some_and(|h| h.etag.is_none()) {
                current = self.read_head(device)?;
                if current.as_ref().map(|h| h.head.seq) != Some(seq) {
                    return Err(protocol("stream head changed after publication"));
                }
            }
        }
        Ok(())
    }

    fn ensure_blob(&self, store: &Mutex<ClipStore>, hash: &str) -> Result<bool, SyncError> {
        let k = self.scoped_key(&format!("blobs/{hash}.enc"));
        if self.head_exists(&k)? {
            return Ok(false);
        }
        let png = lock_store(store)?.read_blob(hash)?;
        if sha256_hex(&png) != hash {
            return Err(protocol("local image blob hash mismatch"));
        }
        match self.put_conditional(&k, &png, None)? {
            ConditionalWrite::Committed(_) => Ok(true),
            ConditionalWrite::PreconditionFailed => {
                // Another device may have uploaded the same blob concurrently.
                if sha256_hex(&self.get_decrypted(&k)?) != hash {
                    return Err(protocol("remote image blob hash mismatch"));
                }
                Ok(false)
            }
        }
    }

    fn fetch_missing_blobs(
        &self,
        store: &Mutex<ClipStore>,
        scope: &str,
        events: &[(String, SyncEvent)],
    ) -> Result<HashMap<String, Vec<u8>>, SyncError> {
        let mut wanted = HashSet::new();
        let mut needed = Vec::new();
        {
            let store = lock_store(store)?;
            let keys: Vec<_> = events.iter().map(|(key, _)| key.clone()).collect();
            let seen = store.seen_legacy_keys(scope, &keys)?;
            for (key, evt) in events {
                if seen.contains(key) {
                    continue;
                }
                if let SyncOp::Upsert {
                    kind: ClipKind::Image,
                    blob_hash: Some(hash),
                    ..
                } = &evt.op
                {
                    if !valid_hash(hash) {
                        return Err(protocol("invalid image blob hash"));
                    }
                    if wanted.insert(hash.clone()) && !store.has_blob(hash) {
                        needed.push(hash.clone());
                    }
                }
            }
        }
        let mut bytes = HashMap::new();
        for result in parallel_map(&needed, |hash| {
            let blob = self.get_decrypted(&self.scoped_key(&format!("blobs/{hash}.enc")))?;
            if sha256_hex(&blob) != *hash {
                return Err(protocol("remote image blob hash mismatch"));
            }
            Ok((hash.clone(), blob))
        }) {
            let (hash, blob) = result?;
            bytes.insert(hash, blob);
        }
        Ok(bytes)
    }

    fn reconcile_legacy(
        &self,
        store: &Mutex<ClipStore>,
        scope: &str,
        device: &str,
        report: &mut SyncReport,
        newest: &mut Option<(i64, String)>,
    ) -> Result<(), SyncError> {
        let marker = format!("v2:{scope}:legacy_scan_at");
        let last = lock_store(store)?
            .get_meta(&marker)?
            .and_then(|s| s.parse::<i64>().ok());
        if last.is_some_and(|last| {
            report.synced_at >= last && report.synced_at.saturating_sub(last) < LEGACY_RECONCILE_MS
        }) {
            return Ok(());
        }
        let prefix = self.scoped_key("events/");
        let local_prefix = self.scoped_key(&format!("events/{device}/"));
        let mut keys: Vec<String> = self
            .list_objects(&prefix)?
            .into_iter()
            .map(|obj| obj.key)
            .filter(|k| !k.starts_with(&local_prefix) && k.ends_with(".enc"))
            .collect();
        keys.sort();
        keys.dedup();
        let seen = lock_store(store)?.seen_legacy_keys(scope, &keys)?;
        keys.retain(|k| !seen.contains(k));

        // Adopt the legacy seen table even when every old key was processed.
        lock_store(store)?.apply_legacy_events(scope, &[], &HashMap::new())?;
        for chunk in keys.chunks(MAX_BATCH_EVENTS) {
            let mut events = Vec::with_capacity(chunk.len());
            for result in parallel_map(chunk, |key| {
                let relative = key
                    .strip_prefix(&prefix)
                    .and_then(|k| k.strip_suffix(".enc"))
                    .ok_or_else(|| protocol("invalid legacy key"))?;
                let (device, id) = relative
                    .split_once('/')
                    .ok_or_else(|| protocol("invalid legacy key"))?;
                check_device(device)?;
                let event: SyncEvent = serde_json::from_slice(&self.get_decrypted(key)?)?;
                check_event(&event, device)?;
                if event.event_id != id {
                    return Err(protocol("legacy event identity does not match its key"));
                }
                Ok((key.clone(), event))
            }) {
                events.push(result?);
            }
            let blobs = self.fetch_missing_blobs(store, scope, &events)?;
            let (applied, latest) =
                lock_store(store)?.apply_legacy_events(scope, &events, &blobs)?;
            report.downloaded_events += events.len();
            report.applied_items += applied;
            merge_latest(newest, latest);
        }
        // Mark the scan only after all chunks committed. Interrupted scans
        // can replay safely using the canonical seen-event table.
        lock_store(store)?.set_meta(&marker, &report.synced_at.to_string())?;
        Ok(())
    }

    fn pull_batches(
        &self,
        store: &Mutex<ClipStore>,
        scope: &str,
        local_device: &str,
        report: &mut SyncReport,
        newest: &mut Option<(i64, String)>,
    ) -> Result<(), SyncError> {
        let prefix = self.scoped_key("v2/heads/");
        let mut heads = self.list_objects(&prefix)?;
        heads.sort_by(|a, b| a.key.cmp(&b.key));
        heads.dedup_by(|a, b| a.key == b.key);
        let listed_keys: HashSet<_> = heads.iter().map(|h| h.key.as_str()).collect();
        // An absent head with a committed local cursor means deletion or
        // rollback, not "nothing new". Do not silently reset a stream.
        for known in lock_store(store)?.remote_devices(scope)? {
            check_device(&known)?;
            if known != local_device && !listed_keys.contains(self.head_key(&known).as_str()) {
                return Err(protocol(
                    "previously observed committed stream head is missing",
                ));
            }
        }
        for listed in heads {
            let Some(device) = listed
                .key
                .strip_prefix(&prefix)
                .and_then(|k| k.strip_suffix(".enc"))
            else {
                continue;
            };
            check_device(device)?;
            if device == local_device {
                continue;
            }
            let cache_key = format!("v2:{scope}:head:{device}");
            let (cursor, cached) = {
                let store = lock_store(store)?;
                (
                    store.remote_cursor(scope, device)?,
                    store.get_meta(&cache_key)?,
                )
            };
            let cached = cached.and_then(|v| serde_json::from_str::<CachedHead>(&v).ok());
            if let Some(cached) = &cached
                && listed.etag.as_deref() == Some(cached.etag.as_str())
                && cached.seq == cursor
            {
                continue;
            }
            let current = self
                .read_head(device)?
                .ok_or_else(|| protocol("listed stream head disappeared"))?;
            if current.head.seq < cursor {
                return Err(protocol(
                    "remote committed sequence is behind the local cursor",
                ));
            }
            if let Some(cached) = &cached
                && cached.seq == current.head.seq
                && cached.batch_sha256 != current.head.batch_sha256
            {
                return Err(protocol(
                    "committed head changed content at the same sequence",
                ));
            }
            // checked_add avoids wrapping an exhausted sequence space.
            let sequences = cursor
                .checked_add(1)
                .into_iter()
                .flat_map(|next| next..=current.head.seq);
            for seq in sequences {
                let plaintext = self.get_decrypted(&self.batch_key(device, seq))?;
                if seq == current.head.seq && sha256_hex(&plaintext) != current.head.batch_sha256 {
                    return Err(protocol("tail batch hash does not match committed head"));
                }
                let batch: EventBatch = serde_json::from_slice(&plaintext)?;
                check_batch(&batch, device, seq)?;
                let events: Vec<_> = batch
                    .events
                    .into_iter()
                    .map(|evt| (self.event_key(device, &evt.event_id), evt))
                    .collect();
                let blobs = self.fetch_missing_blobs(store, scope, &events)?;
                let (applied, latest) =
                    lock_store(store)?.apply_remote_batch(scope, device, seq, &events, &blobs)?;
                report.downloaded_events += events.len();
                report.applied_items += applied;
                merge_latest(newest, latest);
            }
            // Use GET's ETag, not LIST's snapshot, because a writer may have
            // committed a newer head between the list and the read. Caching
            // after the batch transaction is intentionally conservative.
            if let Some(etag) = current.etag {
                let cached = CachedHead {
                    etag,
                    seq: current.head.seq,
                    batch_sha256: current.head.batch_sha256,
                };
                lock_store(store)?.set_meta(&cache_key, &serde_json::to_string(&cached)?)?;
            }
        }
        Ok(())
    }

    fn read_head(&self, device: &str) -> Result<Option<HeadObject>, SyncError> {
        let key = self.head_key(device);
        let Some((body, etag)) = self.get_optional(&key)? else {
            return Ok(None);
        };
        let head = serde_json::from_slice(&crypto::open(&self.key, key.as_bytes(), &body)?)?;
        check_head(&head, device)?;
        Ok(Some(HeadObject { head, etag }))
    }

    /// If-Match guards head advancement; If-None-Match:* makes stream batches
    /// immutable and permits content-addressed blob deduplication. Sign the
    /// conditional header along with the presigned URL.
    fn put_conditional(
        &self,
        key: &str,
        plaintext: &[u8],
        previous_etag: Option<&str>,
    ) -> Result<ConditionalWrite, SyncError> {
        let body = crypto::seal(&self.key, key.as_bytes(), plaintext)?;
        let mut action = self.bucket.put_object(Some(&self.credentials), key);
        let (name, value) = match previous_etag {
            Some(etag) => ("if-match", etag),
            None => ("if-none-match", "*"),
        };
        action.headers_mut().insert(name, value);
        let url = action.sign(Duration::from_secs(300));
        let resp = self.http.put(url).header(name, value).body(body).send()?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            Ok(ConditionalWrite::Committed(
                resp.headers()
                    .get(header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
            ))
        } else if status == 412 {
            Ok(ConditionalWrite::PreconditionFailed)
        } else {
            Err(SyncError::RemoteStatus {
                status,
                body: resp.text().unwrap_or_default(),
            })
        }
    }

    fn get_decrypted(&self, key: &str) -> Result<Vec<u8>, SyncError> {
        Ok(crypto::open(
            &self.key,
            key.as_bytes(),
            &self.get_object(key)?,
        )?)
    }

    fn get_optional(&self, key: &str) -> Result<Option<(Vec<u8>, Option<String>)>, SyncError> {
        let action = self.bucket.get_object(Some(&self.credentials), key);
        let url = action.sign(Duration::from_secs(300));
        let resp = self.http.get(url).send()?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            let etag = resp
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            Ok(Some((resp.bytes()?.to_vec(), etag)))
        } else if status == 404 {
            Ok(None)
        } else {
            Err(SyncError::RemoteStatus {
                status,
                body: resp.text().unwrap_or_default(),
            })
        }
    }

    fn head_exists(&self, key: &str) -> Result<bool, SyncError> {
        let action = self.bucket.head_object(Some(&self.credentials), key);
        let url = action.sign(Duration::from_secs(120));
        let resp = self.http.head(url).send()?;
        let status = resp.status().as_u16();
        if status == 200 {
            Ok(true)
        } else if status == 404 {
            Ok(false)
        } else {
            Err(SyncError::RemoteStatus {
                status,
                body: resp.text().unwrap_or_default(),
            })
        }
    }

    fn get_object(&self, key: &str) -> Result<Vec<u8>, SyncError> {
        let action = self.bucket.get_object(Some(&self.credentials), key);
        let url = action.sign(Duration::from_secs(300));
        let resp = self.http.get(url).send()?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            Ok(resp.bytes()?.to_vec())
        } else {
            Err(SyncError::RemoteStatus {
                status,
                body: resp.text().unwrap_or_default(),
            })
        }
    }

    fn list_objects(&self, prefix: &str) -> Result<Vec<ListedObject>, SyncError> {
        let mut all = Vec::new();
        let mut token: Option<String> = None;

        loop {
            let mut action = self.bucket.list_objects_v2(Some(&self.credentials));
            action.with_prefix(prefix);
            if let Some(tok) = token.as_deref() {
                action.with_continuation_token(tok);
            }
            let url = action.sign(Duration::from_secs(120));
            let resp = self.http.get(url).send()?;
            let status = resp.status().as_u16();
            let xml = resp.text()?;
            if !(200..300).contains(&status) {
                return Err(SyncError::RemoteStatus { status, body: xml });
            }
            let parsed: ListObjectsV2Response =
                ListObjectsV2::parse_response(&xml).map_err(|e| SyncError::Xml(e.to_string()))?;
            for item in parsed.contents {
                all.push(ListedObject {
                    key: item.key,
                    etag: item.etag,
                });
            }
            match parsed.next_continuation_token {
                Some(next) if token.as_deref() != Some(&next) => token = Some(next),
                Some(_) => return Err(protocol("repeated S3 continuation token")),
                None => break,
            }
        }
        Ok(all)
    }
}

fn lock_store(store: &Mutex<ClipStore>) -> Result<MutexGuard<'_, ClipStore>, SyncError> {
    store
        .lock()
        .map_err(|e| SyncError::Worker(format!("store lock poisoned: {e}")))
}

/// Runs `work` over `items` on a bounded pool of scoped threads, returning
/// results in input order. Worker failures are flattened to strings inside
/// the threads (not every error type is `Send`) and re-wrapped afterwards.
fn parallel_map<T, R, F>(items: &[T], work: F) -> Vec<Result<R, SyncError>>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> Result<R, SyncError> + Sync + Send,
{
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let results: Mutex<Vec<(usize, Result<R, String>)>> =
        Mutex::new(Vec::with_capacity(items.len()));
    let next = AtomicUsize::new(0);
    let workers = 8usize.min(items.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let results = &results;
            let next = &next;
            let work = &work;
            scope.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= items.len() {
                        break;
                    }
                    let out = work(&items[i]).map_err(|e| e.to_string());
                    results
                        .lock()
                        .expect("results mutex poisoned")
                        .push((i, out));
                }
            });
        }
    });
    let mut collected = results.into_inner().expect("results mutex poisoned");
    collected.sort_by_key(|(i, _)| *i);
    collected
        .into_iter()
        .map(|(_, r)| r.map_err(SyncError::Worker))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SyncOp;

    fn event(device: &str, id: &str) -> SyncEvent {
        SyncEvent {
            event_id: id.into(),
            device_id: device.into(),
            device_name: "test".into(),
            created_at: 1,
            op: SyncOp::Delete {
                content_hash: "hash".into(),
                deleted_at: 1,
            },
        }
    }

    #[test]
    fn stream_objects_validate_identity_and_reject_duplicate_events() {
        let mut batch = EventBatch {
            version: PROTOCOL_VERSION,
            device_id: "device".into(),
            seq: 1,
            events: vec![event("device", "one")],
        };
        assert!(check_batch(&batch, "device", 1).is_ok());
        assert!(check_batch(&batch, "wrong", 1).is_err());
        assert!(check_batch(&batch, "device", 2).is_err());
        batch.events.push(event("device", "one"));
        assert!(check_batch(&batch, "device", 1).is_err());
        let mut head = StreamHead {
            version: PROTOCOL_VERSION,
            device_id: "device".into(),
            seq: 1,
            batch_sha256: "a".repeat(64),
        };
        assert!(check_head(&head, "device").is_ok());
        head.seq = 0;
        assert!(check_head(&head, "device").is_err());
        assert!(check_device("../oops").is_err());
    }
}

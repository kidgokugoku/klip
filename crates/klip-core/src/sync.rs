use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use reqwest::blocking::Client;
use rusty_s3::{
    Bucket, Credentials, S3Action, UrlStyle,
    actions::{ListObjectsV2, ListObjectsV2Response},
};
use thiserror::Error;
use url::Url;

use crate::config::SyncConfig;
use crate::crypto::{self, CryptoError};
use crate::model::{ClipKind, SyncEvent, SyncOp, SyncReport};
use crate::storage::{ClipStore, StorageError};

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
}

pub struct S3SyncClient {
    bucket: Bucket,
    credentials: Credentials,
    http: Client,
    prefix: String,
    key: [u8; 32],
}

enum PushJob {
    Blob { key: String, png: Vec<u8> },
    Event {
        event_id: String,
        key: String,
        payload: Vec<u8>,
    },
}

enum PushOutcome {
    Blob(bool),
    Event(String),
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
        let bucket = Bucket::new(
            endpoint,
            UrlStyle::Path,
            cfg.bucket.clone(),
            cfg.region.clone(),
        )?;
        let credentials = Credentials::new(
            cfg.access_key_id.clone(),
            cfg.secret_access_key.clone(),
        );
        let http = Client::builder().timeout(Duration::from_secs(30)).build()?;
        let prefix = cfg.prefix.trim_matches('/').to_string();

        Ok(Self {
            bucket,
            credentials,
            http,
            prefix,
            key,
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

    pub fn sync_now(
        &self,
        store: &Mutex<ClipStore>,
        local_device_id: &str,
    ) -> Result<SyncReport, SyncError> {
        let mut report = SyncReport {
            synced_at: ClipStore::now_ms(),
            ..Default::default()
        };

        // The store mutex is held only for short snapshot/mutation phases;
        // every network phase below runs without it, so clipboard capture
        // and sequential paste stay responsive for the whole cycle. Callers
        // that must not overlap cycles gate on their own mutex (the old
        // whole-cycle store lock provided that serialization implicitly).

        // 1. Push pending blobs & events from local outbox. Blob payloads are
        // read under the lock (content-addressed files, local disk), then all
        // network operations run through a bounded worker pool. Events are
        // independent objects, so out-of-order completion is safe; an event
        // is only marked sent after its upload succeeded.
        let mut jobs: Vec<PushJob> = Vec::new();
        {
            let store = lock_store(store)?;
            let pending = store.pending_events()?;
            for (event_id, payload_json, blob_hash) in &pending {
                if let Some(hash) = blob_hash.as_deref()
                    && store.has_blob(hash)
                {
                    let blob_key = self.scoped_key(&format!("blobs/{hash}.enc"));
                    let png = store.read_blob(hash)?;
                    jobs.push(PushJob::Blob { key: blob_key, png });
                }
                let evt_key = self.scoped_key(&format!("events/{local_device_id}/{event_id}.enc"));
                jobs.push(PushJob::Event {
                    event_id: event_id.clone(),
                    key: evt_key,
                    payload: payload_json.as_bytes().to_vec(),
                });
            }
        }
        if !jobs.is_empty() {
            let outcomes = parallel_map(&jobs, |job| self.run_push_job(job));
            let mut first_err: Option<SyncError> = None;
            {
                let store = lock_store(store)?;
                for res in outcomes {
                    match res {
                        Ok(PushOutcome::Blob(counted)) => {
                            if counted {
                                report.uploaded_blobs += 1;
                            }
                        }
                        Ok(PushOutcome::Event(event_id)) => {
                            store.mark_event_sent(&event_id)?;
                            report.uploaded_events += 1;
                        }
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
        }

        // 2. Pull unseen remote events from all devices. Seen keys are
        // resolved with one batched query instead of one query per key.
        let events_prefix = self.scoped_key("events/");
        let mut keys = self.list_all_keys(&events_prefix)?;
        keys.sort();
        let seen = {
            let store = lock_store(store)?;
            store.seen_remote_keys(&keys)?
        };
        let local_prefix = self.scoped_key(&format!("events/{local_device_id}/"));
        let unseen: Vec<String> = keys
            .into_iter()
            .filter(|k| {
                !k.starts_with(&local_prefix) && k.ends_with(".enc") && !seen.contains(k)
            })
            .collect();

        // Download + decrypt + parse in parallel, keeping key order.
        let mut events: Vec<(String, SyncEvent)> = Vec::new();
        for res in parallel_map(&unseen, |key| -> Result<(String, SyncEvent), SyncError> {
            let encrypted = self.get_object(key)?;
            let plaintext = crypto::open(&self.key, key.as_bytes(), &encrypted)?;
            let evt: SyncEvent = serde_json::from_slice(&plaintext)?;
            Ok((key.clone(), evt))
        }) {
            events.push(res?);
        }
        report.downloaded_events = events.len();

        // Fetch missing image blobs in parallel (distinct hashes only).
        // Presence is snapshotted under the lock; a blob that arrives
        // locally in the meantime just makes the download redundant, and
        // applying it later is content-addressed and idempotent.
        let mut blob_map: std::collections::HashMap<String, Vec<u8>> =
            std::collections::HashMap::new();
        let mut wanted: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut needed: Vec<(String, String)> = Vec::new();
        {
            let store = lock_store(store)?;
            for (_, evt) in &events {
                if let SyncOp::Upsert {
                    kind: ClipKind::Image,
                    blob_hash: Some(hash),
                    ..
                } = &evt.op
                    && wanted.insert(hash.clone())
                    && !store.has_blob(hash)
                {
                    needed.push((hash.clone(), self.scoped_key(&format!("blobs/{hash}.enc"))));
                }
            }
        }
        if !needed.is_empty() {
            for res in parallel_map(&needed, |(hash, blob_key)| {
                Ok::<(String, Vec<u8>), SyncError>((hash.clone(), {
                    let enc = self.get_object(blob_key)?;
                    crypto::open(&self.key, blob_key.as_bytes(), &enc)?
                }))
            }) {
                let (hash, bytes) = res?;
                blob_map.insert(hash, bytes);
            }
        }

        // Apply sequentially in key order, exactly as before.
        {
            let mut store = lock_store(store)?;
            let mut newest_ts: i64 = 0;
            for (obj_key, evt) in &events {
                let blob_bytes = if let SyncOp::Upsert {
                    kind: ClipKind::Image,
                    blob_hash: Some(hash),
                    ..
                } = &evt.op
                {
                    blob_map.get(hash).map(|v| v.as_slice())
                } else {
                    None
                };
                if let Some(applied) = store.apply_remote_event(evt, blob_bytes)? {
                    report.applied_items += 1;
                    if applied.last_copied_at >= newest_ts {
                        newest_ts = applied.last_copied_at;
                        report.latest_remote_hash = Some(applied.content_hash);
                    }
                }
                store.mark_remote_event_seen(obj_key)?;
            }

            store.set_meta("last_synced_at", &report.synced_at.to_string())?;
        }
        Ok(report)
    }

    fn run_push_job(&self, job: &PushJob) -> Result<PushOutcome, SyncError> {
        match job {
            PushJob::Blob { key, png } => {
                if self.head_exists(key)? {
                    Ok(PushOutcome::Blob(false))
                } else {
                    let sealed = crypto::seal(&self.key, key.as_bytes(), png)?;
                    self.put_object(key, sealed)?;
                    Ok(PushOutcome::Blob(true))
                }
            }
            PushJob::Event {
                event_id,
                key,
                payload,
            } => {
                let sealed = crypto::seal(&self.key, key.as_bytes(), payload)?;
                self.put_object(key, sealed)?;
                Ok(PushOutcome::Event(event_id.clone()))
            }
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

    fn put_object(&self, key: &str, body: Vec<u8>) -> Result<(), SyncError> {
        let action = self.bucket.put_object(Some(&self.credentials), key);
        let url = action.sign(Duration::from_secs(300));
        let resp = self.http.put(url).body(body).send()?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            Ok(())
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

    fn list_all_keys(&self, prefix: &str) -> Result<Vec<String>, SyncError> {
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
            let parsed: ListObjectsV2Response = ListObjectsV2::parse_response(&xml)
                .map_err(|e| SyncError::Xml(e.to_string()))?;
            for item in parsed.contents {
                all.push(item.key);
            }
            match parsed.next_continuation_token {
                Some(next) => token = Some(next),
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
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let out = work(&items[i]).map_err(|e| e.to_string());
                results.lock().expect("results mutex poisoned").push((i, out));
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

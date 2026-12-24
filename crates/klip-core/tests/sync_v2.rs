//! End-to-end protocol regression tests against a loopback, in-memory S3 double.
//! Every test uses synthetic data, an ephemeral bucket and independent SQLite
//! databases. No network credentials, application database or cloud bucket.
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use klip_core::config::SyncConfig;
use klip_core::crypto;
use klip_core::model::{ClipItem, ClipKind, ClipQuery, NewClipInput, SyncReport};
use klip_core::storage::ClipStore;
use klip_core::sync::S3SyncClient;

const KEY: [u8; 32] = [17; 32];
const PREFIX: &str = "tests/vault/";
const ALPHA: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const BETA: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAW";
const OLD_DEVICE: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAX";

fn head(device: &str) -> String {
    format!("{PREFIX}v2/heads/{device}.enc")
}

fn batch(device: &str, seq: u64) -> String {
    format!("{PREFIX}v2/streams/{device}/{seq:020}.enc")
}

#[derive(Clone)]
struct Object {
    body: Vec<u8>,
    etag: String,
}
#[derive(Debug, Clone)]
struct Request {
    method: String,
    key: String,
}
#[derive(Clone, Copy)]
enum Failure {
    Before,
    AfterPut,
}
#[derive(Default)]
struct RemoteState {
    objects: BTreeMap<String, Object>,
    requests: Vec<Request>,
    failures: HashMap<(String, String), Failure>,
    version: u64,
    page_limit: Option<usize>,
}
impl RemoteState {
    fn put(&mut self, key: String, body: Vec<u8>) -> String {
        self.version += 1;
        let etag = format!("\"{:032x}\"", self.version);
        self.objects.insert(
            key,
            Object {
                body,
                etag: etag.clone(),
            },
        );
        etag
    }
}

struct FakeS3 {
    addr: SocketAddr,
    state: Arc<Mutex<RemoteState>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl FakeS3 {
    fn new() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(RemoteState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let ts = stop.clone();
        let remote = state.clone();
        let worker = thread::spawn(move || {
            while !ts.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Requests use independent connections and each operation
                        // is atomic with respect to the in-memory object map.
                        let state = remote.clone();
                        thread::spawn(move || {
                            if let Err(e) = handle_request(&mut stream, &state) {
                                eprintln!("fake S3 connection: {e}");
                            }
                            // Send FIN only after delivering the complete
                            // response; drain before closing to avoid TCP RST
                            // while the client processes Connection: close.
                            let _ = stream.shutdown(Shutdown::Write);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                            let _ = std::io::copy(&mut stream, &mut std::io::sink());
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("test listener: {e}"),
                }
            }
        });
        Self {
            addr,
            state,
            stop,
            worker: Some(worker),
        }
    }

    fn client(&self) -> S3SyncClient {
        let cfg = SyncConfig {
            endpoint: format!("http://{}", self.addr),
            bucket: "klip-test-bucket".into(),
            region: "auto".into(),
            prefix: PREFIX.trim_end_matches('/').into(),
            access_key_id: "synthetic-key".into(),
            secret_access_key: "synthetic-secret".into(),
            salt_b64: crypto::encode_bytes(&[11; 16]),
            derived_key_b64: Some(crypto::encode_bytes(&KEY)),
            auto_sync_secs: 300,
            push_latest_to_clipboard: false,
        };
        S3SyncClient::from_config(&cfg, None).unwrap()
    }

    fn requests(&self) -> Vec<Request> {
        std::mem::take(&mut self.state.lock().unwrap().requests)
    }

    fn fail(&self, method: &str, key: &str, phase: Failure) {
        self.state
            .lock()
            .unwrap()
            .failures
            .insert((method.into(), key.into()), phase);
    }

    fn allow(&self, method: &str, key: &str) {
        self.state
            .lock()
            .unwrap()
            .failures
            .remove(&(method.into(), key.into()));
    }

    fn get(&self, key: &str) -> Option<Object> {
        self.state.lock().unwrap().objects.get(key).cloned()
    }

    fn put(&self, key: &str, body: Vec<u8>) {
        self.state.lock().unwrap().put(key.into(), body);
    }

    fn remove(&self, key: &str) -> Object {
        self.state
            .lock()
            .unwrap()
            .objects
            .remove(key)
            .expect("test object present")
    }

    fn restore(&self, key: &str, object: Object) {
        self.state
            .lock()
            .unwrap()
            .objects
            .insert(key.into(), object);
    }

    fn legacy_event(&self, event_id: &str, payload: &str) -> String {
        let key = format!("{PREFIX}events/{OLD_DEVICE}/{event_id}.enc");
        let enc = crypto::seal(&KEY, key.as_bytes(), payload.as_bytes()).unwrap();
        self.put(&key, enc);
        key
    }

    fn keys(&self, prefix: &str) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .objects
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect()
    }
}

impl Drop for FakeS3 {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn response(
    stream: &mut TcpStream,
    status: u16,
    body: &[u8],
    etag: Option<&str>,
    head_only: bool,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        304 => "Not Modified",
        404 => "Not Found",
        412 => "Precondition Failed",
        500 => "Internal Server Error",
        _ => "Bad Request",
    };
    let mut packet = Vec::with_capacity(body.len() + 128);
    write!(
        packet,
        "HTTP/1.0 {status} {reason}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    )?;
    if let Some(etag) = etag {
        write!(packet, "ETag: {etag}\r\n")?;
    }
    write!(packet, "\r\n")?;
    if !head_only {
        packet.extend_from_slice(body);
    }
    stream.write_all(&packet)?;
    stream.flush()
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn handle_request(stream: &mut TcpStream, state: &Mutex<RemoteState>) -> std::io::Result<()> {
    // BSD/macOS accept can inherit the listener's O_NONBLOCK status.
    // This test server uses blocking reads/writes per accepted connection.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let (method, target, headers, body) = {
        let mut reader = BufReader::new(&mut *stream);
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut fields = line.split_ascii_whitespace();
        let method = fields.next().unwrap_or("").to_owned();
        let target = fields.next().unwrap_or("").to_owned();
        let mut headers = HashMap::<String, String>::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let length = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        (method, target, headers, body)
    };
    let url = url::Url::parse(&format!("http://localhost{target}")).unwrap();
    let query: HashMap<_, _> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut remote = state.lock().unwrap();
    if method == "GET" && query.get("list-type").is_some_and(|v| v == "2") {
        let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
        remote.requests.push(Request {
            method: "LIST".into(),
            key: prefix.into(),
        });
        if remote
            .failures
            .contains_key(&("LIST".into(), prefix.into()))
        {
            return response(stream, 500, b"injected list failure", None, false);
        }
        let objects: Vec<_> = remote
            .objects
            .iter()
            .filter(|(k, _)| {
                k.starts_with(prefix) && query.get("start-after").is_none_or(|after| *k > after)
            })
            .collect();
        let start = query
            .get("continuation-token")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let limit = remote.page_limit.unwrap_or(1000).min(
            query
                .get("max-keys")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1000),
        );
        let end = (start + limit).min(objects.len());
        let more = end < objects.len();
        let mut xml = format!(
            "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><IsTruncated>{more}</IsTruncated><MaxKeys>{limit}</MaxKeys>"
        );
        if more {
            xml.push_str(&format!(
                "<NextContinuationToken>{end}</NextContinuationToken>"
            ));
        }
        for (key, object) in objects.get(start..end).unwrap_or_default() {
            xml.push_str(&format!("<Contents><Key>{}</Key><ETag>{}</ETag><Size>{}</Size><LastModified>2026-01-01T00:00:00.000Z</LastModified><StorageClass>STANDARD</StorageClass></Contents>",
                xml_escape(key), xml_escape(&object.etag), object.body.len()));
        }
        xml.push_str("</ListBucketResult>");
        return response(stream, 200, xml.as_bytes(), None, false);
    }
    let key = url
        .path()
        .strip_prefix("/klip-test-bucket/")
        .unwrap_or("")
        .to_owned();
    remote.requests.push(Request {
        method: method.clone(),
        key: key.clone(),
    });
    let failure = remote.failures.get(&(method.clone(), key.clone())).copied();
    if matches!(failure, Some(Failure::Before)) {
        return response(
            stream,
            500,
            b"injected failure before commit",
            None,
            method == "HEAD",
        );
    }
    match method.as_str() {
        "HEAD" | "GET" => {
            if let Some(object) = remote.objects.get(&key) {
                if headers
                    .get("if-none-match")
                    .is_some_and(|tag| tag == "*" || tag == &object.etag)
                {
                    response(stream, 304, b"", Some(&object.etag), true)
                } else {
                    response(
                        stream,
                        200,
                        &object.body,
                        Some(&object.etag),
                        method == "HEAD",
                    )
                }
            } else {
                response(stream, 404, b"not found", None, method == "HEAD")
            }
        }
        "PUT" => {
            let existing = remote.objects.get(&key);
            let failed_match = headers
                .get("if-match")
                .is_some_and(|tag| existing.is_none_or(|object| tag != &object.etag && tag != "*"));
            let failed_none = headers.get("if-none-match").is_some_and(|tag| {
                existing.is_some_and(|object| tag == "*" || tag == &object.etag)
            });
            if failed_match || failed_none {
                return response(stream, 412, b"precondition failed", None, false);
            }
            let etag = remote.put(key, body);
            if matches!(failure, Some(Failure::AfterPut)) {
                response(
                    stream,
                    500,
                    b"simulated lost commit acknowledgement",
                    None,
                    false,
                )
            } else {
                response(stream, 200, b"", Some(&etag), false)
            }
        }
        _ => response(stream, 400, b"unsupported test request", None, false),
    }
}

/// All stores are private to one test and discarded even when assertions fail.
struct Device {
    id: &'static str,
    dir: PathBuf,
    store: Option<Mutex<ClipStore>>,
}
impl Device {
    fn new(id: &'static str) -> Self {
        let dir = std::env::temp_dir().join(format!("klip-sync-v2-test-{}", ulid::Ulid::new()));
        let store = Some(Mutex::new(ClipStore::open(&dir).unwrap()));
        Self { id, dir, store }
    }
    fn db(&self) -> &Mutex<ClipStore> {
        self.store.as_ref().unwrap()
    }
    fn reopen(&mut self) {
        drop(self.store.take());
        self.store = Some(Mutex::new(ClipStore::open(&self.dir).unwrap()));
    }
    fn capture_text(&self, text: &str) -> ClipItem {
        self.db()
            .lock()
            .unwrap()
            .capture_local(
                NewClipInput {
                    kind: ClipKind::Text,
                    text: Some(text.into()),
                    png_bytes: None,
                    source_app: Some("synthetic test".into()),
                    copied_at_ms: None,
                    pinned: false,
                    copy_count: None,
                },
                self.id,
                self.id,
                true,
            )
            .unwrap()
            .unwrap()
    }
    fn capture_image(&self) -> ClipItem {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        self.db()
            .lock()
            .unwrap()
            .capture_local(
                NewClipInput {
                    kind: ClipKind::Image,
                    text: None,
                    png_bytes: Some(png.into_inner()),
                    source_app: None,
                    copied_at_ms: None,
                    pinned: false,
                    copy_count: None,
                },
                self.id,
                self.id,
                true,
            )
            .unwrap()
            .unwrap()
    }
    fn sync(&self, server: &FakeS3) -> Result<SyncReport, klip_core::sync::SyncError> {
        server.client().sync_now(self.db(), self.id)
    }
    fn pending(&self) -> usize {
        self.db().lock().unwrap().pending_events().unwrap().len()
    }
    fn items(&self) -> Vec<ClipItem> {
        self.db()
            .lock()
            .unwrap()
            .query_items(&ClipQuery::default())
            .unwrap()
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        drop(self.store.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn assert_only_incremental(requests: &[Request]) {
    for request in requests {
        if request.method == "LIST" {
            assert!(
                request.key.starts_with(&format!("{PREFIX}v2/heads/")),
                "nonincremental listing: {requests:?}"
            );
        }
    }
}

fn get_batches(requests: &[Request]) -> Vec<String> {
    requests
        .iter()
        .filter(|r| r.method == "GET" && r.key.starts_with(&format!("{PREFIX}v2/streams/")))
        .map(|r| r.key.clone())
        .collect()
}

#[test]
fn two_devices_exchange_batches_and_idle_does_not_replay_history() {
    let remote = FakeS3::new();
    // Exercise pagination of discovery independently from the stream sequence.
    remote.state.lock().unwrap().page_limit = Some(1);
    let a = Device::new(ALPHA);
    let mut b = Device::new(BETA);
    for text in ["first test", "second test", "third test"] {
        a.capture_text(text);
    }
    let pushed = a.sync(&remote).unwrap();
    assert_eq!(pushed.uploaded_events, 3);
    assert_eq!(a.pending(), 0);
    assert!(remote.get(&head(ALPHA)).is_some());
    assert_eq!(
        remote.keys(&format!("{PREFIX}v2/streams/{ALPHA}/")),
        vec![batch(ALPHA, 1)]
    );
    let encrypted = remote.get(&batch(ALPHA, 1)).unwrap();
    assert!(crypto::open(&KEY, batch(ALPHA, 1).as_bytes(), &encrypted.body).is_ok());
    assert!(!String::from_utf8_lossy(&encrypted.body).contains("first test"));

    let pulled = b.sync(&remote).unwrap();
    assert_eq!(pulled.downloaded_events, 3);
    assert_eq!(b.items().len(), 3);
    b.reopen();
    remote.requests();
    let idle = b.sync(&remote).unwrap();
    assert_eq!(idle.downloaded_events, 0);
    let requests = remote.requests();
    assert_only_incremental(&requests);
    assert!(get_batches(&requests).is_empty(), "{requests:?}");
    // With one known unchanged head (matching ETag and durable cursor),
    // an idle round trip is exactly the heads listing, not even a head GET.
    assert_eq!(requests.len(), 1, "idle requests: {requests:?}");
    assert_eq!(requests[0].method, "LIST");
    assert!(!requests.iter().any(|r| r.method == "PUT"), "{requests:?}");

    a.capture_text("fourth test");
    a.sync(&remote).unwrap();
    remote.requests();
    let pulled = b.sync(&remote).unwrap();
    assert_eq!(pulled.downloaded_events, 1);
    let requests = remote.requests();
    assert_only_incremental(&requests);
    assert_eq!(get_batches(&requests), vec![batch(ALPHA, 2)]);
    assert_eq!(b.items().len(), 4);

    b.capture_text("independent beta item");
    assert_eq!(b.sync(&remote).unwrap().uploaded_events, 1);
    assert_eq!(a.sync(&remote).unwrap().downloaded_events, 1);
    assert_eq!(a.items().len(), 5);
    assert_eq!(b.items().len(), 5);
}

#[test]
fn failed_head_publish_never_exposes_uncommitted_batch_and_retry_is_immutable() {
    let remote = FakeS3::new();
    let mut a = Device::new(ALPHA);
    let b = Device::new(BETA);
    a.capture_text("first pending");
    a.capture_text("second pending");
    remote.fail("PUT", &head(ALPHA), Failure::Before);
    assert!(a.sync(&remote).is_err());
    assert_eq!(a.pending(), 2);
    assert!(remote.get(&head(ALPHA)).is_none());
    let unpublished = remote.get(&batch(ALPHA, 1)).expect("batch precedes head");
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 0);
    assert!(b.items().is_empty());

    // Restart sender and add another event while the first batch is reserved.
    a.reopen();
    a.capture_text("later pending");
    remote.allow("PUT", &head(ALPHA));
    a.sync(&remote).unwrap();
    if a.pending() > 0 {
        a.sync(&remote).unwrap();
    }
    assert_eq!(a.pending(), 0);
    assert_eq!(
        remote.get(&batch(ALPHA, 1)).unwrap().body,
        unpublished.body,
        "retry must not overwrite an immutable encrypted batch"
    );
    b.sync(&remote).unwrap();
    assert_eq!(b.items().len(), 3);
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 0);
}

#[test]
fn lost_head_ack_is_safe_after_restart() {
    let remote = FakeS3::new();
    let mut a = Device::new(ALPHA);
    let b = Device::new(BETA);
    a.capture_text("committed despite lost acknowledgement");
    remote.fail("PUT", &head(ALPHA), Failure::AfterPut);
    // Some implementations confirm the published head immediately; others
    // leave it reserved until retry. Both must converge without republishing.
    let _ = a.sync(&remote);
    assert!(remote.get(&head(ALPHA)).is_some());
    let first = remote.get(&batch(ALPHA, 1)).unwrap().body;
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 1);
    a.reopen();
    a.capture_text("next event after restart");
    remote.allow("PUT", &head(ALPHA));
    a.sync(&remote).unwrap();
    if a.pending() > 0 {
        a.sync(&remote).unwrap();
    }
    assert_eq!(a.pending(), 0);
    assert_eq!(remote.get(&batch(ALPHA, 1)).unwrap().body, first);
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 1);
    assert_eq!(b.items().len(), 2);
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 0);
}

#[test]
fn missing_committed_batch_never_skips_to_later_sequence() {
    let remote = FakeS3::new();
    let a = Device::new(ALPHA);
    let mut b = Device::new(BETA);
    a.capture_text("first batch");
    a.sync(&remote).unwrap();
    a.capture_text("second batch");
    a.sync(&remote).unwrap();
    let missing = remote.remove(&batch(ALPHA, 1));
    assert!(b.sync(&remote).is_err());
    assert!(b.items().is_empty());
    b.reopen();
    remote.restore(&batch(ALPHA, 1), missing);
    remote.requests();
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 2);
    assert!(get_batches(&remote.requests()).contains(&batch(ALPHA, 1)));
    assert_eq!(b.items().len(), 2);
}

#[test]
fn missing_blob_does_not_apply_or_checkpoint_a_partial_batch() {
    let remote = FakeS3::new();
    let a = Device::new(ALPHA);
    let mut b = Device::new(BETA);
    a.capture_text("text in same batch as image");
    let im = a.capture_image();
    let blob = format!("{PREFIX}blobs/{}.enc", im.content_hash);
    assert_eq!(a.sync(&remote).unwrap().uploaded_events, 2);
    let requests = remote.requests();
    let pos = |key: &str| {
        requests
            .iter()
            .position(|r| r.method == "PUT" && r.key == key)
            .unwrap()
    };
    assert!(pos(&blob) < pos(&batch(ALPHA, 1)));
    assert!(pos(&batch(ALPHA, 1)) < pos(&head(ALPHA)));
    let missing = remote.remove(&blob);
    assert!(b.sync(&remote).is_err());
    assert!(b.items().is_empty());
    b.reopen();
    remote.restore(&blob, missing);
    remote.requests();
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 2);
    assert!(get_batches(&remote.requests()).contains(&batch(ALPHA, 1)));
    assert_eq!(b.items().len(), 2);
    let store = b.db().lock().unwrap();
    assert!(store.has_blob(&im.content_hash));
    assert_eq!(
        store.read_blob(&im.content_hash).unwrap(),
        a.db().lock().unwrap().read_blob(&im.content_hash).unwrap()
    );
}

#[test]
fn existing_v1_history_imported_once_without_reupload() {
    let remote = FakeS3::new();
    let old = Device::new(OLD_DEVICE);
    let mut b = Device::new(BETA);
    old.capture_text("synthetic legacy history");
    let events = old.db().lock().unwrap().pending_events().unwrap();
    let legacy_key = remote.legacy_event(&events[0].0, &events[0].1);
    let report = b.sync(&remote).unwrap();
    assert_eq!(report.downloaded_events, 1);
    assert_eq!(report.uploaded_events, 0);
    assert_eq!(b.items().len(), 1);
    assert!(
        remote
            .requests()
            .iter()
            .any(|r| r.method == "GET" && r.key == legacy_key)
    );
    assert!(remote.keys(&format!("{PREFIX}v2/")).is_empty());
    b.reopen();
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 0);
    let requests = remote.requests();
    assert_only_incremental(&requests);
    assert!(!requests.iter().any(|r| r.key == legacy_key));
}

#[test]
fn large_legacy_import_cost_is_not_repeated_and_late_old_keys_reconcile() {
    let remote = FakeS3::new();
    remote.state.lock().unwrap().page_limit = Some(17);
    let old = Device::new(OLD_DEVICE);
    let mut b = Device::new(BETA);
    // 9 pages of old history, enough to catch pagination and detect accidental
    // per-cycle scans even if the implementation never GETs seen events.
    const LEGACY_COUNT: usize = 153;
    for i in 0..LEGACY_COUNT {
        old.capture_text(&format!("legacy synthetic item {i}"));
    }
    let events = old.db().lock().unwrap().pending_events().unwrap();
    for (id, payload, _) in &events {
        remote.legacy_event(id, payload);
    }
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, LEGACY_COUNT);
    assert_eq!(b.db().lock().unwrap().stats().unwrap().0, LEGACY_COUNT);
    let requests = remote.requests();
    let legacy_prefix = format!("{PREFIX}events/");
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "LIST" && r.key == legacy_prefix)
            .count(),
        9
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "GET" && r.key.starts_with(&legacy_prefix))
            .count(),
        LEGACY_COUNT
    );

    // A v1 device can publish an older ULID after we've already seen newer
    // ones. It must not be discarded on the next periodic reconciliation.
    let new = old.capture_text("late legacy event");
    let (_, payload, _) = old
        .db()
        .lock()
        .unwrap()
        .pending_events()
        .unwrap()
        .into_iter()
        .find(|(_, payload, _)| payload.contains(&new.content_hash))
        .unwrap();
    let mut event: klip_core::model::SyncEvent = serde_json::from_str(&payload).unwrap();
    event.event_id = "00000000000000000000000001".into();
    let late_key = remote.legacy_event(&event.event_id, &serde_json::to_string(&event).unwrap());

    b.reopen();
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 0);
    let requests = remote.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "LIST" && r.key == format!("{PREFIX}v2/heads/"))
            .count(),
        1
    );
    assert_eq!(requests.iter().filter(|r| r.method == "LIST").count(), 1);
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "GET" && r.key.starts_with(&legacy_prefix))
            .count(),
        0
    );
    assert!(get_batches(&requests).is_empty());

    // Age only the migration time in the synthetic SQLite file to exercise
    // the 24-hour fallback without a real clock delay or internal test hooks.
    let conn = rusqlite::Connection::open(b.dir.join("klip.sqlite")).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE sync_state SET value='0' WHERE key LIKE 'v2:%:legacy_scan_at'",
            []
        )
        .unwrap(),
        1
    );
    drop(conn);
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 1);
    assert_eq!(b.db().lock().unwrap().stats().unwrap().0, LEGACY_COUNT + 1);
    let requests = remote.requests();
    assert!(
        requests
            .iter()
            .any(|r| r.method == "GET" && r.key == late_key)
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "GET" && r.key.starts_with(&legacy_prefix))
            .count(),
        1,
        "reconciliation should not redownload old events"
    );
}

#[test]
fn bounded_batches_reduce_request_count_and_only_unseen_batch_is_fetched() {
    let remote = FakeS3::new();
    let a = Device::new(ALPHA);
    let b = Device::new(BETA);
    const MAX_BATCH_EVENTS: usize = 128;
    const EVENT_COUNT: usize = MAX_BATCH_EVENTS * 2 + 17;
    for i in 0..EVENT_COUNT {
        a.capture_text(&format!("batched synthetic item {i}"));
    }
    assert_eq!(a.sync(&remote).unwrap().uploaded_events, EVENT_COUNT);
    assert_eq!(a.pending(), 0);
    let requests = remote.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "PUT" && r.key.starts_with(&format!("{PREFIX}v2/streams/")))
            .count(),
        3
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "PUT" && r.key == head(ALPHA))
            .count(),
        3
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method == "PUT" && r.key.starts_with(&format!("{PREFIX}events/")))
            .count(),
        0
    );
    assert_eq!(
        remote.keys(&format!("{PREFIX}v2/streams/{ALPHA}/")),
        (1..=3).map(|seq| batch(ALPHA, seq)).collect::<Vec<_>>()
    );

    assert_eq!(b.sync(&remote).unwrap().downloaded_events, EVENT_COUNT);
    assert_eq!(b.db().lock().unwrap().stats().unwrap().0, EVENT_COUNT);
    let mut batches = get_batches(&remote.requests());
    batches.sort();
    assert_eq!(
        batches,
        (1..=3).map(|seq| batch(ALPHA, seq)).collect::<Vec<_>>()
    );

    a.capture_text("one new event");
    a.sync(&remote).unwrap();
    remote.requests();
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 1);
    let requests = remote.requests();
    assert_only_incremental(&requests);
    assert_eq!(get_batches(&requests), vec![batch(ALPHA, 4)]);
    assert_eq!(b.db().lock().unwrap().stats().unwrap().0, EVENT_COUNT + 1);
}

#[test]
fn cloned_device_with_conflicting_reserved_sequence_fails_closed() {
    let remote = FakeS3::new();
    let a = Device::new(ALPHA);
    // Two different local databases falsely identifying as the same device.
    let clone = Device::new(ALPHA);
    let b = Device::new(BETA);
    a.capture_text("original reserved event");
    clone.capture_text("conflicting cloned device event");
    remote.fail("PUT", &head(ALPHA), Failure::Before);
    assert!(a.sync(&remote).is_err());
    let first = remote.get(&batch(ALPHA, 1)).unwrap();
    assert!(remote.get(&head(ALPHA)).is_none());

    assert!(
        clone.sync(&remote).is_err(),
        "must not overwrite someone else's immutable batch"
    );
    assert_eq!(clone.pending(), 1);
    assert_eq!(remote.get(&batch(ALPHA, 1)).unwrap().body, first.body);
    assert!(remote.get(&head(ALPHA)).is_none());

    remote.allow("PUT", &head(ALPHA));
    assert_eq!(a.sync(&remote).unwrap().uploaded_events, 1);
    // The cloned writer must not interpret the now-committed sequence as
    // acknowledgement of its own different reserved batch.
    assert!(clone.sync(&remote).is_err());
    assert_eq!(clone.pending(), 1);
    assert_eq!(remote.get(&batch(ALPHA, 1)).unwrap().body, first.body);
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 1);
    assert_eq!(b.items()[0].title, "original reserved event");
}

#[test]
fn disappearance_of_known_head_is_not_silently_accepted() {
    let remote = FakeS3::new();
    let a = Device::new(ALPHA);
    let mut b = Device::new(BETA);
    a.capture_text("already synchronized history");
    a.sync(&remote).unwrap();
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 1);
    b.reopen();
    let missing = remote.remove(&head(ALPHA));
    assert!(b.sync(&remote).is_err());
    assert_eq!(b.items().len(), 1);
    remote.restore(&head(ALPHA), missing);
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 0);

    a.capture_text("next incremental event");
    a.sync(&remote).unwrap();
    remote.requests();
    assert_eq!(b.sync(&remote).unwrap().downloaded_events, 1);
    assert_eq!(get_batches(&remote.requests()), vec![batch(ALPHA, 2)]);
    assert_eq!(b.items().len(), 2);
}

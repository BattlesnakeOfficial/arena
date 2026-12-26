use super::game::{Failure, Job};
use crate::object_store::ObjectStore;
use axum::body::Bytes;
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Semaphore, watch},
    time::timeout,
};

const IO: Duration = Duration::from_secs(5);
pub(super) fn key(path: &str, id: uuid::Uuid, variant: &str) -> String {
    let input = format!("v1/{}/{path}/{id}/{variant}", path.len());
    format!("exporter/v1/{}", hex::encode(Sha256::digest(input)))
}
fn envelope(payload: &[u8], expiry: u64) -> Vec<u8> {
    let mut data = b"GIF1".to_vec();
    data.extend(expiry.to_be_bytes());
    data.extend((payload.len() as u64).to_be_bytes());
    data.extend(payload);
    let checksum = Sha256::digest(&data);
    data.extend(checksum);
    data
}
fn unpack(data: Vec<u8>, now: u64) -> Option<Bytes> {
    let end = data.len().checked_sub(32)?;
    let header = data.get(..20)?;
    let expiry = u64::from_be_bytes(header[4..12].try_into().ok()?);
    let len = u64::from_be_bytes(header[12..].try_into().ok()?);
    if &header[..4] != b"GIF1"
        || expiry <= now
        || end <= 20
        || len != (end - 20) as u64
        || Sha256::digest(&data[..end])[..] != data[end..]
    {
        return None;
    }
    Some(Bytes::from(data).slice(20..end))
}
fn seconds() -> u64 {
    Utc::now().timestamp().unsigned_abs()
}

/// A still-valid cached render, or `None` on a miss, an expired or corrupt
/// entry, or a store error. Never renders.
async fn read(store: &dyn ObjectStore, key: &str) -> Option<Bytes> {
    match timeout(IO, store.get(key)).await {
        Ok(Ok(Some(data))) => unpack(data, seconds()),
        Ok(Ok(None)) => None,
        Err(_) => {
            tracing::warn!("export cache read failed for {key}: timed out");
            None
        }
        Ok(Err(e)) => {
            tracing::warn!("export cache read failed for {key}: {e:#}");
            None
        }
    }
}
/// Cache-only lookup for the site's `GET /games/{id}/gif`. Only finished
/// games are ever persisted, so anything else is a miss.
pub(super) async fn cached(store: &dyn ObjectStore, key: &str, finished: bool) -> Option<Bytes> {
    if !finished || !store.is_configured() {
        return None;
    }
    read(store, key).await
}

/// Where a flight's bytes came from.
#[derive(Clone, Copy)]
enum Source {
    Saved,
    Fresh,
}
type FlightOutput = Result<(Bytes, Source), Failure>;

/// How one caller got its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Delivery {
    /// The saved copy, whether this caller read it or joined the read.
    Cached,
    /// A new render this caller started.
    Rendered,
    /// A new render another caller had already started.
    Shared,
}
impl Delivery {
    fn new(source: Source, joined: bool) -> Self {
        match (source, joined) {
            (Source::Saved, _) => Self::Cached,
            (Source::Fresh, false) => Self::Rendered,
            (Source::Fresh, true) => Self::Shared,
        }
    }
}

type Flights = HashMap<(String, bool), watch::Sender<Option<FlightOutput>>>;
pub(crate) struct ExportPool {
    admission: Arc<Semaphore>,
    active: Arc<Semaphore>,
    flights: Mutex<Flights>,
    #[cfg(test)]
    pub(crate) probe: Probe,
}
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Probe {
    pub renders: std::sync::atomic::AtomicUsize,
    pub micros: std::sync::atomic::AtomicU64,
    pub barrier: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}
struct Leader {
    pool: Arc<ExportPool>,
    key: (String, bool),
}
impl Drop for Leader {
    fn drop(&mut self) {
        self.pool.flights.lock().unwrap().remove(&self.key);
    }
}
impl ExportPool {
    pub(crate) fn new(active: usize, queue: usize) -> Self {
        Self {
            admission: Arc::new(Semaphore::new(active + queue)),
            active: Arc::new(Semaphore::new(active)),
            flights: Mutex::default(),
            #[cfg(test)]
            probe: Probe::default(),
        }
    }
    #[cfg(test)]
    pub(crate) fn occupancy(&self) -> (usize, usize, usize) {
        let map = self.flights.lock().unwrap();
        (
            self.admission.available_permits(),
            map.len(),
            map.values().map(watch::Sender::receiver_count).sum(),
        )
    }
    pub(super) async fn run(
        self: Arc<Self>,
        key: String,
        job: Job,
        finished: bool,
        gif: bool,
    ) -> Result<(Bytes, Delivery), Failure> {
        let (mut rx, joined) = {
            let mut map = self.flights.lock().unwrap();
            let identity = (key, finished);
            if let Some(tx) = map.get(&identity) {
                (tx.subscribe(), true)
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(identity.clone(), tx.clone());
                let leader = Leader {
                    pool: self.clone(),
                    key: identity,
                };
                tokio::spawn(async move {
                    let result = leader.pool.produce(&leader.key.0, job, finished, gif).await;
                    drop(leader);
                    tx.send_replace(Some(result));
                });
                (rx, false)
            }
        };
        rx.changed().await.map_err(|_| Failure::Unavailable)?;
        let (bytes, source) = rx
            .borrow_and_update()
            .clone()
            .ok_or(Failure::Unavailable)??;
        Ok((bytes, Delivery::new(source, joined)))
    }
    async fn produce(&self, key: &str, job: Job, finished: bool, gif: bool) -> FlightOutput {
        let store = job.state.object_store.clone();
        let persist = finished && store.is_configured();
        let ttl = job.state.config.exporter_cache_ttl_secs;
        if persist && let Some(bytes) = read(store.as_ref(), key).await {
            return Ok((bytes, Source::Saved));
        }
        let permits = if gif {
            let admitted = self
                .admission
                .clone()
                .try_acquire_owned()
                .map_err(|_| Failure::Busy)?;
            let active = self
                .active
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| Failure::Unavailable)?;
            Some((admitted, active))
        } else {
            None
        };
        let frames = job.frames().await?;
        let bytes = tokio::task::spawn_blocking(move || {
            let _permits = permits;
            #[cfg(test)]
            let pool = job.state.exports.clone();
            #[cfg(test)]
            if let Some(barrier) = pool.probe.barrier.lock().unwrap().take() {
                barrier.recv_timeout(Duration::from_secs(15)).unwrap();
            }
            #[cfg(test)]
            let start = std::time::Instant::now();
            let output = job.render(frames);
            #[cfg(test)]
            {
                use std::sync::atomic::Ordering::SeqCst;
                pool.probe
                    .micros
                    .store(start.elapsed().as_micros() as u64, SeqCst);
                pool.probe.renders.fetch_add(1, SeqCst);
            }
            output
        })
        .await
        .map_err(|_| Failure::Unavailable)??;
        if persist {
            match timeout(
                IO,
                store.put(key, envelope(&bytes, seconds().saturating_add(ttl))),
            )
            .await
            {
                Ok(Ok(())) => {}
                Err(_) => tracing::warn!("export cache write failed for {key}: timed out"),
                Ok(Err(e)) => tracing::warn!("export cache write failed for {key}: {e:#}"),
            }
        }
        Ok((bytes, Source::Fresh))
    }
}
#[test]
fn delivery_depends_on_source_then_membership() {
    for (source, joined, expected) in [
        (Source::Saved, false, Delivery::Cached),
        (Source::Saved, true, Delivery::Cached),
        (Source::Fresh, false, Delivery::Rendered),
        (Source::Fresh, true, Delivery::Shared),
    ] {
        assert_eq!(Delivery::new(source, joined), expected);
    }
}
#[test]
fn strict_expiry_and_integrity() {
    let data = envelope(b"payload", 42);
    assert_eq!(unpack(data.clone(), 41).unwrap(), &b"payload"[..]);
    assert!(unpack(data.clone(), 42).is_none());
    for i in 0..data.len() {
        let mut bad = data.clone();
        bad[i] ^= 1;
        assert!(unpack(bad, 0).is_none());
    }
    assert!(unpack(envelope(b"", 42), 0).is_none());
}

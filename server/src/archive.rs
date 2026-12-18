//! Read side of the game archive (`native_backup.rs` is the only write
//! side; Play objects were written by the engine-DB writer that DEV-1545
//! removed): serves archived games (imported Play stubs, pruned native
//! games) to the public game endpoints through the same shapes as
//! DB-backed games.
//!
//! Three object shapes, one decode path: v1/v2 Play (`GameExport`,
//! `EngineGame`-shaped `game`) and v2-family native (`NativeGameExport`,
//! `NativeGameHeader` `game` — ignored on read). The ROW decides which
//! (`ArchiveRowKind`: `engine_game_id` set ⇒ Play). Cached representation
//! is raw JSON text (`Box<RawValue>`), so the cache weight is real bytes;
//! parsing happens per request for the frames served.

use std::collections::HashMap;
use std::sync::Arc;

use color_eyre::eyre::Context as _;
use uuid::Uuid;

/// Default for env `ARCHIVE_CACHE_MAX_BYTES`.
pub const DEFAULT_ARCHIVE_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Hard ceilings on one object: compressed before decompression (bounds a
/// zip-bomb's input), decompressed after. Legit archives are KBs-to-low-MBs
/// (~200x below either cap).
const MAX_ARCHIVE_COMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const MAX_ARCHIVE_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Per-entry overhead in the cache weight: a Box pointer per Vec slot plus
/// allocator rounding per allocation.
const RAW_ENTRY_OVERHEAD: usize = 16;

/// Caps concurrent archive decode/parse CPU on the 1-vCPU prod box for
/// the HTTP archive read paths (game pages). Why it stays: guards work
/// outside the job worker, which cja's job concurrency cannot see. Never
/// held across the storage fetch.
static ARCHIVE_DECODE_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// How a `games` row's archive object is shaped. Computed from the row —
/// `engine_game_id IS NOT NULL` ⇒ Play — never from the object, and no
/// UPDATE writes `engine_game_id`, so the kind is immutable per row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveRowKind {
    /// `engine_game_id IS NOT NULL` — a `GameExport` (v1 or v2) object.
    Play,
    /// `engine_game_id IS NULL` — a `NativeGameExport` (DEV-1980) object.
    Native,
}

/// One decoded archive object: raw JSON text, nothing parsed into trees.
/// Parsed `serde_json::Value` trees cost 15-30x their text, so the cache
/// never stores them; serve-time parsing works from this raw text.
#[derive(Debug)]
pub struct ArchivedGame {
    /// The object's self-declared format version, if any (v2-family only).
    archive_version: Option<i32>,
    /// The object's self-declared game id, if any (v2-family only).
    game_id: Option<String>,
    game: Box<serde_json::value::RawValue>,
    frames: Vec<Box<serde_json::value::RawValue>>,
    /// Sum of stored raw text lengths + per-entry overhead; the cache weight.
    cached_bytes: usize,
}

impl ArchivedGame {
    /// The object's self-declared format version, if any (v2-family only).
    pub(crate) fn archive_version(&self) -> Option<i32> {
        self.archive_version
    }

    /// The object's self-declared game id, if any (v2-family only).
    pub(crate) fn archive_game_id(&self) -> Option<&str> {
        self.game_id.as_deref()
    }

    /// Parse the engine game header — Play rows only (native rows never
    /// call this; their `Game` comes from the arena row).
    pub fn parse_game(&self) -> cja::Result<crate::engine_models::EngineGame> {
        serde_json::from_str(self.game.get()).wrap_err("Failed to parse archived game header")
    }

    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    pub fn last_frame(&self) -> Option<&serde_json::value::RawValue> {
        self.frames.last().map(|v| &**v)
    }

    /// All frames, in turn order — the websocket replay path.
    pub fn frames(&self) -> &[Box<serde_json::value::RawValue>] {
        &self.frames
    }

    /// Frames `[offset, offset+limit)` clamped to the frame count.
    /// Saturating arithmetic: a `usize::MAX` limit (or any huge
    /// offset+limit) can never overflow.
    pub fn frame_slice(&self, offset: usize, limit: usize) -> &[Box<serde_json::value::RawValue>] {
        let len = self.frames.len();
        let start = offset.min(len);
        let end = offset.saturating_add(limit).min(len);
        &self.frames[start..end]
    }

    pub fn cached_bytes(&self) -> usize {
        self.cached_bytes
    }
}

/// Load failure classification for callers: 404 vs 500.
#[derive(Debug)]
pub enum LoadArchiveError {
    /// The games row points at an object absent from the bucket: archive
    /// data loss. Logged as ERROR inside `load`; callers serve 404.
    ObjectMissing { path: String },
    /// Storage failure, timeout, or a corrupt/oversized object: 500.
    Failed(cja::color_eyre::Report),
}

/// Decode target. Unknown top-level fields (v1's `exported_at`; v2's
/// `exported_at`) are ignored by serde's default tolerance, and `game` is
/// captured as raw text whatever shape it carries — that IS the
/// v1/v2/native compatibility. v2-family objects (Play v2 and native)
/// self-describe with `archive_version` and `game_id`; v1 Play objects
/// carry neither (None). Surfaced for DEV-1981's prune confirm; not
/// counted in `cached_bytes` (two scalars).
#[derive(serde::Deserialize)]
struct ArchivedExport {
    archive_version: Option<i32>,
    game_id: Option<String>,
    game: Box<serde_json::value::RawValue>,
    frames: Vec<Box<serde_json::value::RawValue>>,
}

/// Decompress one archive object and capture its members as raw text;
/// handles Play v1/v2 and native objects alike — the `game` member is
/// validated only for Play rows (native headers are not EngineGame-shaped
/// and are ignored on read). Pure CPU — callers run it on the blocking
/// pool under [`ARCHIVE_DECODE_SLOT`], never an async worker.
pub(crate) fn decode_archive_object(
    compressed: &[u8],
    kind: ArchiveRowKind,
) -> cja::Result<ArchivedGame> {
    if compressed.len() > MAX_ARCHIVE_COMPRESSED_BYTES {
        return Err(cja::color_eyre::eyre::eyre!(
            "Archive object exceeds the compressed-size cap ({} > {} bytes)",
            compressed.len(),
            MAX_ARCHIVE_COMPRESSED_BYTES
        ));
    }
    let json = zstd::decode_all(compressed).wrap_err("Failed to decompress archive object")?;
    if json.len() > MAX_ARCHIVE_DECOMPRESSED_BYTES {
        return Err(cja::color_eyre::eyre::eyre!(
            "Archive object exceeds the decompressed-size cap ({} > {} bytes)",
            json.len(),
            MAX_ARCHIVE_DECOMPRESSED_BYTES
        ));
    }
    let export: ArchivedExport =
        serde_json::from_slice(&json).wrap_err("Failed to parse archive object")?;
    // Validate the game header's shape once — Play objects only, AT DECODE
    // (not serve): keeps serve-time parse_game unable to fail on cached
    // data and guarantees a bad-header Play object is never cached (the
    // error path returns before any cache insert).
    if matches!(kind, ArchiveRowKind::Play) {
        serde_json::from_str::<crate::engine_models::EngineGame>(export.game.get())
            .wrap_err("Archived game header has an invalid shape")?;
    }
    let cached_bytes = export.game.get().len()
        + RAW_ENTRY_OVERHEAD
        + export
            .frames
            .iter()
            .map(|f| f.get().len() + RAW_ENTRY_OVERHEAD)
            .sum::<usize>();
    Ok(ArchivedGame {
        archive_version: export.archive_version,
        game_id: export.game_id,
        game: export.game,
        frames: export.frames,
        cached_bytes,
    })
}

/// Cache state guarded by a `std::sync::Mutex` with poison recovery.
struct CacheState {
    /// A cached object is valid only for the exact `gcs_path` that fetched
    /// it (DEV-2344: a repointed row must never be served the old path's
    /// bytes) — the third tuple element is that fetch path.
    entries: HashMap<Uuid, (Arc<ArchivedGame>, usize, Arc<str>)>,
    /// Insertion order; front = oldest = evicted first (FIFO).
    order: std::collections::VecDeque<Uuid>,
    /// Per-key async mutexes for singleflight. Removed by
    /// [`InFlightGuard`]'s Drop when the last holder goes away — cancelled
    /// loads can't leak.
    in_flight: HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>,
    bytes: usize,
}

/// Byte-bounded FIFO cache of decoded archive objects keyed by arena
/// `game_id`. No TTL: entries are immutable terminal games (failed rows
/// are never cached — DEV-3002 — because a re-archive can overwrite their
/// object at the same key), and all mutable serve-time state (authors,
/// suppressed shouts) is applied outside the cache.
pub struct ArchiveCache {
    max_bytes: usize,
    state: std::sync::Mutex<CacheState>,
}

impl ArchiveCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            state: std::sync::Mutex::new(CacheState {
                entries: HashMap::new(),
                order: std::collections::VecDeque::new(),
                in_flight: HashMap::new(),
                bytes: 0,
            }),
        }
    }

    /// False when the cap is 0 (caching disabled — `load` still serves).
    pub(crate) fn is_enabled(&self) -> bool {
        self.max_bytes > 0
    }

    /// A hit requires the stored fetch path to equal the requested one:
    /// an entry cached under an old `gcs_path` is a miss (DEV-2344 — a
    /// repointed row can never be served the old path's bytes).
    pub fn peek(&self, game_id: Uuid, gcs_path: &str) -> Option<Arc<ArchivedGame>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .get(&game_id)
            .filter(|(_, _, cached_path)| **cached_path == *gcs_path)
            .map(|(value, _, _)| value.clone())
    }

    /// Insert + evict FIFO while `bytes > max_bytes` (an entry heavier than
    /// the whole cap evicts itself: served now, not retained). An existing
    /// entry for the same path is left alone (singleflight won); an
    /// existing entry for a DIFFERENT path is replaced — the row was
    /// repointed, so the new object wins, at the back of the eviction
    /// order.
    fn insert(&self, game_id: Uuid, gcs_path: &str, value: Arc<ArchivedGame>, weight: usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .entries
            .get(&game_id)
            .is_some_and(|(_, _, cached_path)| &**cached_path == gcs_path)
        {
            return;
        }
        if let Some((_, old_weight, _)) = state.entries.remove(&game_id) {
            state.bytes -= old_weight;
            state.order.retain(|id| *id != game_id);
        }
        state
            .entries
            .insert(game_id, (value, weight, Arc::from(gcs_path)));
        state.order.push_back(game_id);
        state.bytes += weight;
        while state.bytes > self.max_bytes {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some((_, weight, _)) = state.entries.remove(&oldest) {
                state.bytes -= weight;
            }
        }
    }

    /// Acquire the per-key lock (inserting it if absent). The returned
    /// guard releases the mutex on drop and removes the map entry iff the
    /// map still holds this exact `Arc` (`Arc::ptr_eq`) and
    /// `Arc::strong_count(&lock) == 2` (map + this guard), checked under
    /// the state mutex.
    async fn lock_key(self: &Arc<Self>, game_id: Uuid) -> InFlightGuard {
        let lock = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .in_flight
                .entry(game_id)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let guard = lock.clone().lock_owned().await;
        InFlightGuard {
            cache: self.clone(),
            key: game_id,
            lock,
            guard: Some(guard),
        }
    }

    #[cfg(test)]
    fn in_flight_len(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight.len()
    }

    /// Tests only: whether ANY entry exists for this game, whatever path
    /// cached it (the path-blind probe `cached()` builds on).
    #[cfg(test)]
    fn peek_any(&self, game_id: Uuid) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.contains_key(&game_id)
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.bytes
    }
}

/// RAII holder of a per-key load mutex: the load future holds this across
/// its awaits, so same-game fetches coalesce, and the `in_flight` map entry
/// is cleaned up even when the future is cancelled mid-fetch.
pub(crate) struct InFlightGuard {
    cache: Arc<ArchiveCache>,
    key: Uuid,
    lock: Arc<tokio::sync::Mutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // Release the async mutex BEFORE counting: the OwnedMutexGuard
        // holds its own Arc clone, and the `== 2` check below wants exactly
        // map + this struct's `lock` clone.
        self.guard.take();
        let mut state = self.cache.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = state.in_flight.get(&self.key)
            && Arc::ptr_eq(current, &self.lock)
            && Arc::strong_count(&self.lock) == 2
        {
            state.in_flight.remove(&self.key);
        }
    }
}

/// Reads archived games from object storage through the [`crate::object_store::ObjectStore`]
/// seam, caching decoded objects (bounded in cache-resident raw-text bytes).
#[derive(Clone)]
pub struct ArchiveReader {
    store: Arc<dyn crate::object_store::ObjectStore>,
    cache: Arc<ArchiveCache>,
    fetch_timeout: std::time::Duration,
}

impl ArchiveReader {
    pub fn new(store: Arc<dyn crate::object_store::ObjectStore>, max_cache_bytes: usize) -> Self {
        Self {
            store,
            cache: Arc::new(ArchiveCache::new(max_cache_bytes)),
            fetch_timeout: std::time::Duration::from_secs(10),
        }
    }

    /// Tests only: exercise the timeout arm without waiting 10 s.
    #[cfg(test)]
    pub fn with_fetch_timeout(mut self, d: std::time::Duration) -> Self {
        self.fetch_timeout = d;
        self
    }

    /// Load one game's decoded archive, from cache when cached. Same-game
    /// loads coalesce on a per-key mutex (singleflight); nothing partial is
    /// ever cached — insertion happens only after fetch + decode fully
    /// succeed. A missing object is logged as ERROR (archive data loss) and
    /// returned as [`LoadArchiveError::ObjectMissing`].
    pub async fn load(
        &self,
        game_id: Uuid,
        gcs_path: &str,
        kind: ArchiveRowKind,
    ) -> Result<Arc<ArchivedGame>, LoadArchiveError> {
        if let Some(hit) = self.cache.peek(game_id, gcs_path) {
            return Ok(hit);
        }
        if !self.cache.is_enabled() {
            let archived = self.fetch_and_decode(game_id, gcs_path, kind).await?;
            return Ok(Arc::new(archived));
        }
        let _guard = self.cache.lock_key(game_id).await;
        if let Some(hit) = self.cache.peek(game_id, gcs_path) {
            return Ok(hit);
        }
        let archived = self.fetch_and_decode(game_id, gcs_path, kind).await?;
        let weight = archived.cached_bytes();
        let archived = Arc::new(archived);
        self.cache
            .insert(game_id, gcs_path, archived.clone(), weight);
        Ok(archived)
    }

    /// Load one game's decoded archive WITHOUT consulting or populating
    /// the cache — the FAILED-row rule (DEV-3002). A failed native
    /// game's object can be a partial prefix that a still-failed
    /// re-archive overwrites at the SAME failed-era key (DEV-3005), and
    /// the cache cannot tell same-path bytes apart, so a failed-era
    /// fetch must never seed an entry; the finished-era load (at the
    /// canonical key — a different path) then re-fetches the complete
    /// object. Fetch timeout, decode slot, and data-loss logging are
    /// identical to [`ArchiveReader::load`].
    pub async fn load_uncached(
        &self,
        game_id: Uuid,
        gcs_path: &str,
        kind: ArchiveRowKind,
    ) -> Result<Arc<ArchivedGame>, LoadArchiveError> {
        let archived = self.fetch_and_decode(game_id, gcs_path, kind).await?;
        Ok(Arc::new(archived))
    }

    async fn fetch_and_decode(
        &self,
        game_id: Uuid,
        gcs_path: &str,
        kind: ArchiveRowKind,
    ) -> Result<ArchivedGame, LoadArchiveError> {
        let fetch_started = std::time::Instant::now();
        let compressed = tokio::time::timeout(self.fetch_timeout, self.store.get(gcs_path))
            .await
            .map_err(|_| {
                LoadArchiveError::Failed(cja::color_eyre::eyre::eyre!(
                    "Archive fetch timed out after {:?} for game {game_id}",
                    self.fetch_timeout
                ))
            })?
            .map_err(LoadArchiveError::Failed)?;
        let fetch_ms = fetch_started.elapsed().as_millis() as u64;
        let Some(compressed) = compressed else {
            tracing::error!(
                game_id = %game_id,
                path = gcs_path,
                "Archived game object missing from bucket — archive data loss"
            );
            return Err(LoadArchiveError::ObjectMissing {
                path: gcs_path.to_string(),
            });
        };
        let compressed_bytes = compressed.len();
        let decode_started = std::time::Instant::now();
        // The permit is moved into the closure: no cancellation path frees
        // the slot mid-decode.
        let permit = ARCHIVE_DECODE_SLOT.acquire().await.map_err(|_| {
            LoadArchiveError::Failed(cja::color_eyre::eyre::eyre!("Archive decode slot closed"))
        })?;
        let decoded = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            decode_archive_object(&compressed, kind)
        })
        .await
        .map_err(|e| {
            LoadArchiveError::Failed(cja::color_eyre::eyre::eyre!(
                "Archive decode task panicked: {e}"
            ))
        })?
        .map_err(LoadArchiveError::Failed)?;
        let decode_ms = decode_started.elapsed().as_millis() as u64;
        tracing::info!(
            game_id = %game_id,
            path = gcs_path,
            compressed_bytes,
            cached_bytes = decoded.cached_bytes(),
            fetch_ms,
            decode_ms,
            "Served game from archive"
        );
        Ok(decoded)
    }

    /// Parse one raw frame to a `Value` and run the same public prep as DB
    /// frames (author fill, suppressed-shout strip, `normalize_public_frame`).
    /// Works identically for Play frames (EngineGameFrame-shaped) and
    /// native frames (raw `turns.frame_data`) — both are the engine's
    /// public PascalCase frame shape.
    pub(crate) fn prepare_frame(
        raw: &serde_json::value::RawValue,
        authors: &HashMap<String, String>,
        suppressed: &HashMap<String, std::collections::HashSet<String>>,
    ) -> cja::Result<serde_json::Value> {
        let mut frame: serde_json::Value =
            serde_json::from_str(raw.get()).wrap_err("Failed to parse archived frame")?;
        crate::routes::game::api::prepare_public_frame(&mut frame, authors, suppressed);
        Ok(frame)
    }

    /// Tests only: whether a decoded object for this game sits in the cache
    /// (DEV-1981 asserts the prune confirm never populates it). Path-blind
    /// by design — "any entry for this game".
    #[cfg(test)]
    pub(crate) fn cached(&self, game_id: Uuid) -> bool {
        self.cache.peek_any(game_id)
    }

    /// Parse + prep a page of frames (<= 100, up to a few hundred KB of
    /// text) off the async workers, under [`ARCHIVE_DECODE_SLOT`].
    pub async fn prepare_frame_page(
        &self,
        archived: Arc<ArchivedGame>,
        offset: usize,
        limit: usize,
        authors: HashMap<String, String>,
        suppressed: HashMap<String, std::collections::HashSet<String>>,
    ) -> cja::Result<Vec<serde_json::Value>> {
        let permit = ARCHIVE_DECODE_SLOT
            .acquire()
            .await
            .wrap_err("Archive decode slot closed")?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            archived
                .frame_slice(offset, limit)
                .iter()
                .map(|raw| Self::prepare_frame(raw, &authors, &suppressed))
                .collect::<cja::Result<Vec<_>>>()
        })
        .await
        .wrap_err("Archive page parse task panicked")?
    }

    /// The clip window's frames for one archived game, in ascending turn
    /// order, parsed as EngineGameFrames. The window is computed inside the
    /// closure from the object's final frame's `Turn` via
    /// `crate::clips::clip_window` (frames are ascending, so the
    /// last parsed frame's Turn is the game's last turn). Any frame that
    /// fails to parse, or lacks a numeric `Turn`, fails the whole call — a
    /// clip must not drop or reorder frames (unlike the social card, which
    /// renders an empty board for an unparseable frame). `Ok(vec![])` for a
    /// frameless object. Parsing runs on the blocking pool under
    /// [`ARCHIVE_DECODE_SLOT`]; the permit moves into the closure.
    ///
    /// DEV-3015: the window is unknown until the whole archive validates
    /// (it depends on the final frame's Turn), so the closure scans twice —
    /// validate everything while keeping only the latest turn, then convert
    /// just the in-window frames. Peak memory is bounded by the window plus
    /// one transient parsed frame, not the archive: a parsed `Value` per
    /// frame for a whole 64 MiB object (dq:archive-window-memory,
    /// coordinator ruling 2026-12-09) stacked on the cached raw object and
    /// could OOM-restart the shared 1 GiB prod instance.
    pub async fn frames_for_clip(
        &self,
        archived: Arc<ArchivedGame>,
        earning_turn: Option<i32>,
    ) -> cja::Result<Vec<crate::engine_models::EngineGameFrame>> {
        let permit = ARCHIVE_DECODE_SLOT
            .acquire()
            .await
            .wrap_err("Archive decode slot closed")?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // Shared by both scans: a frame is valid only when it parses
            // AND carries a numeric Turn, and the parsed tree is returned
            // so each scan can drop it as soon as it is done with it.
            fn parse_frame(
                raw: &serde_json::value::RawValue,
            ) -> cja::Result<(serde_json::Value, i64)> {
                let frame: serde_json::Value =
                    serde_json::from_str(raw.get()).wrap_err("Failed to parse archived frame")?;
                // A missing or non-numeric Turn fails the whole call, on
                // the same path as a parse failure: the window filter
                // below must never silently drop a turn from the clip.
                let turn = frame
                    .get("Turn")
                    .and_then(serde_json::Value::as_i64)
                    .ok_or_else(|| {
                        cja::color_eyre::eyre::eyre!("Archived frame lacks a numeric Turn")
                    })?;
                Ok((frame, turn))
            }
            // Scan one: validate EVERY frame, retaining only the most
            // recent turn — each parsed Value dies at the end of its
            // iteration. The window is not computed and no frame is
            // converted until the whole archive has validated.
            let mut last_turn: Option<i32> = None;
            for raw in archived.frames() {
                let (_, turn) = parse_frame(raw)?;
                last_turn = Some(i32::try_from(turn).unwrap_or(i32::MAX));
            }
            let last_turn = last_turn.unwrap_or(0);
            let (from, to) = crate::clips::clip_window(earning_turn, last_turn);
            // Scan two: every frame already validated above, so this
            // filter selects in-window frames without ever dropping a
            // malformed one — only their typed conversion happens here.
            // Excluded frames are parsed and dropped again, never kept.
            let mut window_frames: Vec<crate::engine_models::EngineGameFrame> = Vec::new();
            for raw in archived.frames() {
                let (frame, turn) = parse_frame(raw)?;
                if turn >= i64::from(from) && turn <= i64::from(to) {
                    window_frames.push(
                        serde_json::from_value(frame)
                            .wrap_err("Failed to parse archived clip frame as an engine frame")?,
                    );
                }
            }
            Ok(window_frames)
        })
        .await
        .wrap_err("Archive clip-frames task panicked")?
    }

    /// The explicit-window twin of [`Self::frames_for_clip`]: one pass
    /// parses every raw frame as a Value — validating ALL of them (a
    /// parse failure or a missing/non-numeric Turn fails the whole call;
    /// the window filter never silently drops a malformed frame) — but
    /// retains only the in-window frames, so peak memory is bounded by
    /// the window, not the archive
    /// (dq:archive-window-memory, coordinator ruling 2026-12-09: archive
    /// objects reach 64 MiB decompressed; a parsed `Value` per frame for
    /// the whole game would stack that on top of the cached raw object).
    /// Used by DEV-2886's game clips.
    pub async fn frames_for_window(
        &self,
        archived: Arc<ArchivedGame>,
        from_turn: i32,
        to_turn: i32,
    ) -> cja::Result<Vec<crate::engine_models::EngineGameFrame>> {
        let permit = ARCHIVE_DECODE_SLOT
            .acquire()
            .await
            .wrap_err("Archive decode slot closed")?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // One pass: validate every raw frame, push only the in-window
            // ones (out-of-window `Value`s are dropped as soon as their
            // Turn is read) — validation and selection share one scan
            // because, unlike `frames_for_clip`, the window is known
            // before the first frame is parsed.
            let mut window_frames: Vec<crate::engine_models::EngineGameFrame> = Vec::new();
            for raw in archived.frames() {
                let frame: serde_json::Value =
                    serde_json::from_str(raw.get()).wrap_err("Failed to parse archived frame")?;
                // A missing or non-numeric Turn fails the whole call, on
                // the same path as a parse failure — for every frame,
                // in-window or not: the window filter must never
                // silently drop a malformed frame.
                let turn = frame
                    .get("Turn")
                    .and_then(serde_json::Value::as_i64)
                    .ok_or_else(|| {
                        cja::color_eyre::eyre::eyre!("Archived frame lacks a numeric Turn")
                    })?;
                if turn >= i64::from(from_turn) && turn <= i64::from(to_turn) {
                    window_frames.push(
                        serde_json::from_value(frame)
                            .wrap_err("Failed to parse archived clip frame as an engine frame")?,
                    );
                }
            }
            Ok(window_frames)
        })
        .await
        .wrap_err("Archive clip-frames task panicked")?
    }

    /// Find the archived frame whose `Turn` field equals `turn`, parsed as a
    /// `Value` (DEV-1981: move-request fallback for pruned games). Frames are
    /// in ascending turn order, so the scan stops past `turn`. Parsing runs
    /// on the blocking pool under [`ARCHIVE_DECODE_SLOT`]. The permit moves
    /// into the closure so it outlives the blocking task.
    pub async fn frame_for_turn(
        &self,
        archived: Arc<ArchivedGame>,
        turn: i32,
    ) -> cja::Result<Option<serde_json::Value>> {
        let permit = ARCHIVE_DECODE_SLOT
            .acquire()
            .await
            .wrap_err("Archive decode slot closed")?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            for raw in archived.frames() {
                let frame: serde_json::Value =
                    serde_json::from_str(raw.get()).wrap_err("Failed to parse archived frame")?;
                match frame.get("Turn").and_then(serde_json::Value::as_i64) {
                    Some(t) if t == i64::from(turn) => return Ok(Some(frame)),
                    Some(t) if t > i64::from(turn) => break,
                    _ => continue, // missing/non-numeric Turn: skip defensively
                }
            }
            Ok(None)
        })
        .await
        .wrap_err("Archive turn-lookup task panicked")?
    }

    /// The last of the first `limit` frames — `usize::MAX` for the final
    /// frame overall — parsed as a `Value` (DEV-1981: the social card's
    /// fallback for pruned games; `usize::MAX` mirrors `get_latest_frame`,
    /// a small limit mirrors `get_turn_frames_page(0, N)`-then-last, whose
    /// offset indexes the renderable frames exactly as the archive stores
    /// them). Parsing runs on the blocking pool under
    /// [`ARCHIVE_DECODE_SLOT`]. The permit moves into the closure so it
    /// outlives the blocking task. `Ok(None)` for a frameless object.
    pub async fn last_frame_within(
        &self,
        archived: Arc<ArchivedGame>,
        limit: usize,
    ) -> cja::Result<Option<serde_json::Value>> {
        let permit = ARCHIVE_DECODE_SLOT
            .acquire()
            .await
            .wrap_err("Archive decode slot closed")?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            archived
                .frame_slice(0, limit)
                .last()
                .map(|raw| serde_json::from_str(raw.get()))
                .transpose()
                .wrap_err("Failed to parse archived frame")
        })
        .await
        .wrap_err("Archive frame-lookup task panicked")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::InMemoryObjectStore;
    use crate::object_store::ObjectStore as _;
    use crate::routes::game::api::fixtures as fx;

    fn reader(store: Arc<InMemoryObjectStore>, cap: usize) -> ArchiveReader {
        ArchiveReader::new(store, cap)
    }

    /// A native v2 archive object wrapping `frames` (the
    /// `frames_for_window`/`frames_for_clip` fixture shape: header and
    /// export timestamp exactly as DEV-2886's test built them).
    fn window_archive(frames: Vec<serde_json::Value>) -> Arc<ArchivedGame> {
        let object = serde_json::json!({
            "archive_version": 2,
            "game_id": "66666666-6666-6666-6666-666666666666",
            "game": {"game_type": "Standard", "board_size": "11x11", "status": "finished"},
            "frames": frames,
            "exported_at": "2026-12-09T00:00:00Z",
        });
        Arc::new(decode_archive_object(&fx::zstd_json(&object, 9), ArchiveRowKind::Native).unwrap())
    }

    #[test]
    fn decode_v1_keeps_raw_text_and_counts_frames() {
        let compressed = fx::v1_archive("11111111-1111-1111-1111-111111111111");
        let archived = decode_archive_object(&compressed, ArchiveRowKind::Play).unwrap();
        assert_eq!(archived.frame_count(), 2);
        assert!(archived.cached_bytes() > 0);
        // Blanking happens at prep, not decode: the raw text still carries
        // the secret URL.
        assert!(archived.frames()[0].get().contains("snake.example.com"));
        // v1 Play objects carry no self-describing header: both accessors
        // are None (surfaced for DEV-1981's prune confirm).
        assert_eq!(archived.archive_version(), None);
        assert_eq!(archived.archive_game_id(), None);
    }

    #[test]
    fn decode_v2_ignores_unknown_top_level_fields() {
        let compressed = fx::v2_archive("22222222-2222-2222-2222-222222222222");
        let archived = decode_archive_object(&compressed, ArchiveRowKind::Play).unwrap();
        assert_eq!(archived.frame_count(), 2);
        assert!(archived.cached_bytes() > 0);
        let game = archived.parse_game().unwrap();
        assert_eq!(game.width, 15);
        // v2 objects self-describe: version + play id (DEV-1981 confirm).
        assert_eq!(archived.archive_version(), Some(2));
        assert_eq!(
            archived.archive_game_id(),
            Some("22222222-2222-2222-2222-222222222222")
        );
    }

    #[test]
    fn decode_native_object_succeeds_without_header_validation() {
        let compressed = fx::native_archive(
            "33333333-3333-3333-3333-333333333333",
            "44444444-4444-4444-4444-444444444444",
        );
        let archived = decode_archive_object(&compressed, ArchiveRowKind::Native).unwrap();
        assert_eq!(archived.frame_count(), 2);
        assert!(archived.cached_bytes() > 0);
        assert_eq!(archived.archive_version(), Some(2));
        assert_eq!(
            archived.archive_game_id(),
            Some("33333333-3333-3333-3333-333333333333")
        );
    }

    #[test]
    fn decode_native_object_with_play_kind_fails_loudly() {
        let compressed = fx::native_archive(
            "33333333-3333-3333-3333-333333333333",
            "44444444-4444-4444-4444-444444444444",
        );
        // The NativeGameHeader is not EngineGame-shaped: a mis-kindred row
        // 500s loudly instead of serving garbage.
        assert!(decode_archive_object(&compressed, ArchiveRowKind::Play).is_err());
    }

    #[test]
    fn decode_play_object_with_bad_header_shape_fails() {
        let game = serde_json::json!({
            "ID": "g", "Status": "complete", "Width": "not-a-number"
        });
        let object = serde_json::json!({ "game": game, "frames": [] });
        let compressed = fx::zstd_json(&object, 3);
        assert!(decode_archive_object(&compressed, ArchiveRowKind::Play).is_err());
    }

    #[test]
    fn decode_truncated_zstd_fails() {
        let compressed = fx::v1_archive("55555555-5555-5555-5555-555555555555");
        let truncated = &compressed[..compressed.len() / 2];
        assert!(decode_archive_object(truncated, ArchiveRowKind::Play).is_err());
    }

    #[test]
    fn decode_rejects_oversized_input_before_decompressing() {
        let oversized = vec![0u8; MAX_ARCHIVE_COMPRESSED_BYTES + 1];
        assert!(decode_archive_object(&oversized, ArchiveRowKind::Play).is_err());
    }

    #[test]
    fn cached_weight_is_stored_bytes() {
        let compressed = fx::v1_archive("66666666-6666-6666-6666-666666666666");
        let archived = decode_archive_object(&compressed, ArchiveRowKind::Play).unwrap();

        let json = zstd::decode_all(compressed.as_slice()).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let game_len = serde_json::to_string(&value["game"]).unwrap().len();
        let frames_len: usize = value["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| serde_json::to_string(f).unwrap().len() + RAW_ENTRY_OVERHEAD)
            .sum();

        assert_eq!(
            archived.cached_bytes(),
            game_len + RAW_ENTRY_OVERHEAD + frames_len
        );
    }

    #[test]
    fn frames_accessor_and_frame_slice_clamp() {
        let compressed = fx::v1_archive("77777777-7777-7777-7777-777777777777");
        let archived = decode_archive_object(&compressed, ArchiveRowKind::Play).unwrap();
        assert_eq!(archived.frames().len(), archived.frame_count());
        assert_eq!(
            archived.frame_slice(1, usize::MAX).len(),
            archived.frame_count() - 1
        );
        // No overflow panic in debug, no wrap in release.
        assert_eq!(archived.frame_slice(usize::MAX, 1).len(), 0);
        assert_eq!(archived.frame_slice(0, 0).len(), 0);
    }

    /// dq:archive-window-memory (coordinator ruling 2026-12-09):
    /// `frames_for_window` validates EVERY raw frame — an out-of-window
    /// malformed frame fails the call exactly like an in-window one
    /// (the scan retains only the window, but never skips validation) —
    /// and returns exactly the in-window frames, in order.
    #[tokio::test]
    async fn frames_for_window_validates_all_frames_and_returns_only_the_window() {
        let store = Arc::new(InMemoryObjectStore::default());
        let reader = reader(store, 0);

        // Turns 0..=4: the window (1, 3) selects 1, 2, 3 — in order,
        // nothing else; a window wider than the game returns the lot.
        let frames: Vec<serde_json::Value> = (0..=4)
            .map(|turn| fx::native_frame_json(turn, "window-snake"))
            .collect();
        let archived = window_archive(frames);
        let window = reader
            .frames_for_window(archived.clone(), 1, 3)
            .await
            .unwrap();
        let turns: Vec<i32> = window.iter().map(|frame| frame.turn).collect();
        assert_eq!(turns, vec![1, 2, 3]);
        let all = reader.frames_for_window(archived, 0, 100).await.unwrap();
        assert_eq!(all.len(), 5);

        // An OUT-of-window frame with a non-numeric Turn fails the whole
        // call: validation is total, whether or not the frame would be
        // retained (the retain-in-scan change must not weaken it).
        let mut frames: Vec<serde_json::Value> = (0..=4)
            .map(|turn| fx::native_frame_json(turn, "window-snake"))
            .collect();
        frames[4]["Turn"] = serde_json::json!("not-a-number");
        let bad = window_archive(frames);
        // Turn 4 is outside the requested window (1, 3) and still fails.
        let result = reader.frames_for_window(bad, 1, 3).await;
        assert!(
            result.is_err(),
            "an out-of-window malformed frame must fail the call"
        );
    }

    /// DEV-3015: validation is total — a malformed frame far outside the
    /// clip window still fails the whole call, with the exact numeric
    /// Turn error, whether the Turn is a non-number or missing.
    #[tokio::test]
    async fn frames_for_clip_validates_outside_window() {
        let store = Arc::new(InMemoryObjectStore::default());
        let reader = reader(store, 0);
        let base = || {
            (0..=40)
                .map(|turn| fx::native_frame_json(turn, "clip-snake"))
                .collect::<Vec<serde_json::Value>>()
        };

        // Turns 0..=40 with earning turn 2: the window is 0..=7, so frame
        // 30 sits far outside it; the final frame stays valid, so the
        // failure is the mid-archive frame's, not a last-frame one.
        let mut frames = base();
        frames[30]["Turn"] = serde_json::json!("thirty");
        let err = reader
            .frames_for_clip(window_archive(frames), Some(2))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Archived frame lacks a numeric Turn");

        let mut frames = base();
        frames[30].as_object_mut().unwrap().remove("Turn");
        let err = reader
            .frames_for_clip(window_archive(frames), Some(2))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Archived frame lacks a numeric Turn");
    }

    /// Error priority: every frame's Turn is validated (scan one) before
    /// any in-window frame is converted (scan two) — so an out-of-window
    /// missing Turn beats an in-window conversion failure, and a bad
    /// non-Turn field outside the window never fails the call at all.
    #[tokio::test]
    async fn frames_for_clip_preserves_error_priority() {
        let store = Arc::new(InMemoryObjectStore::default());
        let reader = reader(store, 0);
        let earning = Some(2); // window 0..=7 over turns 0..=40

        // Frame 1 is in-window with a Food that cannot convert; frame 30
        // is out-of-window with a non-numeric Turn. The Turn error wins.
        let mut frames: Vec<serde_json::Value> = (0..=40)
            .map(|turn| fx::native_frame_json(turn, "clip-snake"))
            .collect();
        frames[1]["Food"] = serde_json::json!("not-an-array");
        frames[30]["Turn"] = serde_json::json!("thirty");
        let err = reader
            .frames_for_clip(window_archive(frames), earning)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Archived frame lacks a numeric Turn");

        // Frame 30 restored: the in-window string Food parses fine as a
        // Value and fails at the typed conversion instead.
        let mut frames: Vec<serde_json::Value> = (0..=40)
            .map(|turn| fx::native_frame_json(turn, "clip-snake"))
            .collect();
        frames[1]["Food"] = serde_json::json!("not-an-array");
        let err = reader
            .frames_for_clip(window_archive(frames), earning)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Failed to parse archived clip frame as an engine frame"
        );

        // The same bad Food on the OUT-of-window frame 30 succeeds: only
        // parse failures and Turn problems are total.
        let mut frames: Vec<serde_json::Value> = (0..=40)
            .map(|turn| fx::native_frame_json(turn, "clip-snake"))
            .collect();
        frames[30]["Food"] = serde_json::json!("not-an-array");
        let selected = reader
            .frames_for_clip(window_archive(frames), earning)
            .await
            .unwrap();
        let turns: Vec<i32> = selected.iter().map(|frame| frame.turn).collect();
        assert_eq!(turns, (0..=7).collect::<Vec<i32>>());
    }

    /// DEV-3015's long fixture: a 1,000-frame archive selects exactly the
    /// window — turns 480..=505 for earning turn 500 (26 frames),
    /// 979..=999 for None — and the complete typed results equal an
    /// independent deserialization of those fixture frames, in order.
    /// The old single-pass scan held all 1,000 parsed Values at once; the
    /// new one holds none between iterations (see the PR comment).
    #[tokio::test]
    async fn frames_for_clip_long_window() {
        let store = Arc::new(InMemoryObjectStore::default());
        let reader = reader(store, 0);

        let frames: Vec<serde_json::Value> = (0..=999)
            .map(|turn| fx::native_frame_json(turn, "clip-snake"))
            .collect();
        let expected: Vec<crate::engine_models::EngineGameFrame> = (480..=505)
            .map(|turn| fx::native_frame_json(turn, "clip-snake"))
            .map(|frame| serde_json::from_value(frame).unwrap())
            .collect();
        let result = reader
            .frames_for_clip(window_archive(frames), Some(500))
            .await
            .unwrap();
        assert_eq!(result.len(), 26);
        let turns: Vec<i32> = result.iter().map(|frame| frame.turn).collect();
        assert_eq!(turns, (480..=505).collect::<Vec<i32>>());
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );

        // A NULL earning turn falls back to the last turn: 979..=999.
        let frames: Vec<serde_json::Value> = (0..=999)
            .map(|turn| fx::native_frame_json(turn, "clip-snake"))
            .collect();
        let result = reader
            .frames_for_clip(window_archive(frames), None)
            .await
            .unwrap();
        let turns: Vec<i32> = result.iter().map(|frame| frame.turn).collect();
        assert_eq!(turns, (979..=999).collect::<Vec<i32>>());

        // A frameless object returns an empty vector.
        let result = reader
            .frames_for_clip(window_archive(vec![]), None)
            .await
            .unwrap();
        assert!(result.is_empty());
    }

    /// The window's `last_turn` is the FINAL frame's turn, not the
    /// maximum: with turns [0, 40, 3, 1, 3] and no earning turn the
    /// window is 0..=3 (turn 40 excluded) and duplicate turns keep their
    /// relative input order. Distinct snake IDs pin which frame landed
    /// where — identical board occupancy would hide a swap. The turn-zero
    /// frame carries an explicit null `TimingMicros` (the addedb91
    /// capture's corner case): it must deserialize to the same default
    /// map as a missing key, with no public-API normalization here.
    #[tokio::test]
    async fn frames_for_clip_uses_final_not_maximum_turn() {
        let store = Arc::new(InMemoryObjectStore::default());
        let reader = reader(store, 0);

        let snake_ids = ["dup-a", "dup-b", "dup-c", "dup-d", "dup-e"];
        let turns = [0, 40, 3, 1, 3];
        let mut frames: Vec<serde_json::Value> = turns
            .iter()
            .zip(snake_ids)
            .map(|(&turn, snake_id)| fx::native_frame_json(turn, snake_id))
            .collect();
        frames[0]["Snakes"][0]["TimingMicros"] = serde_json::Value::Null;
        let result = reader
            .frames_for_clip(window_archive(frames), None)
            .await
            .unwrap();

        let got: Vec<(i32, String)> = result
            .iter()
            .map(|frame| (frame.turn, frame.snakes[0].id.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                (0, "dup-a".to_string()),
                (3, "dup-c".to_string()),
                (1, "dup-d".to_string()),
                (3, "dup-e".to_string()),
            ]
        );
        let missing_key: crate::engine_models::EngineGameFrame =
            serde_json::from_value(fx::native_frame_json(0, "dup-a")).unwrap();
        assert_eq!(
            result[0].snakes[0].timing_micros,
            missing_key.snakes[0].timing_micros
        );
        assert!(result[0].snakes[0].timing_micros.is_empty());
    }

    #[tokio::test]
    async fn archive_cache_evicts_to_byte_cap() {
        let store = Arc::new(InMemoryObjectStore::default());
        let a = fx::v1_archive("88888888-8888-8888-8888-888888888888");
        // Same fixture shape with a different play id: identical cached
        // weight, so the cap (one entry's weight) retains exactly one.
        let b = fx::v1_archive("99999999-9999-9999-9999-999999999999");
        let id_a = Uuid::new_v4();
        let id_b = Uuid::new_v4();
        let weight = decode_archive_object(&a, ArchiveRowKind::Play)
            .unwrap()
            .cached_bytes();
        store.put("a", a).await.unwrap();
        store.put("b", b).await.unwrap();

        let r = reader(store.clone(), weight);
        r.load(id_a, "a", ArchiveRowKind::Play).await.unwrap();
        assert!(r.cache.peek(id_a, "a").is_some());
        r.load(id_b, "b", ArchiveRowKind::Play).await.unwrap();
        assert!(r.cache.peek(id_a, "a").is_none(), "oldest entry evicted");
        assert!(r.cache.peek(id_b, "b").is_some());
        assert!(r.cache.bytes() <= weight);
    }

    #[tokio::test]
    async fn concurrent_loads_of_same_game_fetch_once() {
        let store = Arc::new(InMemoryObjectStore::default());
        store
            .put(
                "games/2026/10/31/x.json.zst",
                fx::v1_archive("aaaaaaaa-1111-1111-1111-111111111111"),
            )
            .await
            .unwrap();
        let r = reader(store.clone(), DEFAULT_ARCHIVE_CACHE_MAX_BYTES);
        let id = Uuid::new_v4();
        let (first, second) = tokio::join!(
            r.load(id, "games/2026/10/31/x.json.zst", ArchiveRowKind::Play),
            r.load(id, "games/2026/10/31/x.json.zst", ArchiveRowKind::Play),
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(store.get_count(), 1);
    }

    /// A store whose `get` pends until notified: lets a load be observed
    /// mid-fetch and then released (or aborted).
    struct PendStore {
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl crate::object_store::ObjectStore for PendStore {
        async fn put(&self, _path: &str, _bytes: Vec<u8>) -> cja::Result<()> {
            Ok(())
        }

        async fn put_if_absent(&self, _path: &str, _bytes: Vec<u8>) -> cja::Result<bool> {
            Ok(true)
        }

        async fn get(&self, _path: &str) -> cja::Result<Option<Vec<u8>>> {
            self.gate.notified().await;
            Ok(None)
        }
    }

    #[tokio::test]
    async fn cancelled_load_releases_in_flight() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let store = Arc::new(PendStore { gate });
        let r = ArchiveReader::new(store, DEFAULT_ARCHIVE_CACHE_MAX_BYTES);
        let id = Uuid::new_v4();

        let reader = r.clone();
        let task = tokio::spawn(async move { reader.load(id, "p", ArchiveRowKind::Play).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while r.cache.in_flight_len() != 1 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while r.cache.in_flight_len() != 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn fetch_timeout_is_failed() {
        struct NeverStore;
        #[async_trait::async_trait]
        impl crate::object_store::ObjectStore for NeverStore {
            async fn put(&self, _path: &str, _bytes: Vec<u8>) -> cja::Result<()> {
                Ok(())
            }
            async fn put_if_absent(&self, _path: &str, _bytes: Vec<u8>) -> cja::Result<bool> {
                Ok(true)
            }
            async fn get(&self, _path: &str) -> cja::Result<Option<Vec<u8>>> {
                std::future::pending().await
            }
        }
        let r = ArchiveReader::new(Arc::new(NeverStore), DEFAULT_ARCHIVE_CACHE_MAX_BYTES)
            .with_fetch_timeout(std::time::Duration::from_millis(50));
        let started = std::time::Instant::now();
        let result = r
            .load(Uuid::new_v4(), "any", ArchiveRowKind::Play)
            .await
            .unwrap_err();
        assert!(matches!(result, LoadArchiveError::Failed(_)));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn decode_slot_admits_two_at_a_time() {
        let first = ARCHIVE_DECODE_SLOT.acquire().await.unwrap();
        let second = ARCHIVE_DECODE_SLOT.acquire().await.unwrap();
        assert!(ARCHIVE_DECODE_SLOT.try_acquire().is_err());
        drop(first);
        drop(second);
        assert!(ARCHIVE_DECODE_SLOT.try_acquire().is_ok());
    }

    /// DEV-2344: an entry cached under an old `gcs_path` can never satisfy
    /// a new-path load. Repoint the row mid-flight: the new-path load
    /// fetches the new bytes, the second new-path load is a cache hit, and
    /// a straggler old-path load (a request that read the row before the
    /// repoint) can still serve the old object without ever poisoning a
    /// later new-path load.
    #[tokio::test]
    async fn stale_path_entry_is_a_miss() {
        let store = Arc::new(InMemoryObjectStore::default());
        let id = Uuid::new_v4();
        // Two objects whose headers differ in a visible way (Width).
        let old = fx::v1_archive("cccccccc-3333-3333-3333-333333333333");
        let new = {
            let json = zstd::decode_all(old.as_slice()).unwrap();
            let mut value: serde_json::Value = serde_json::from_slice(&json).unwrap();
            value["game"]["Width"] = serde_json::json!(19);
            let text = serde_json::to_vec(&value).unwrap();
            zstd::stream::encode_all(text.as_slice(), 3).unwrap()
        };
        let width_of = |bytes: &[u8]| {
            let json = zstd::decode_all(bytes).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
            value["game"]["Width"].as_i64().unwrap()
        };
        let (old_w, new_w) = (width_of(&old), width_of(&new));
        assert_ne!(old_w, new_w);
        store.put("old", old).await.unwrap();
        store.put("new", new).await.unwrap();

        let r = reader(store.clone(), DEFAULT_ARCHIVE_CACHE_MAX_BYTES);
        // Prime the cache under the old path (the row before the repoint).
        let served = r.load(id, "old", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(served.parse_game().unwrap().width as i64, old_w);
        assert_eq!(store.get_count(), 1);

        // Repoint: a new-path load must NOT hit the old-path entry.
        let served = r.load(id, "new", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(served.parse_game().unwrap().width as i64, new_w);
        assert_eq!(store.get_count(), 2, "old-path entry was a miss");
        // And it is now cached under the new path.
        r.load(id, "new", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(store.get_count(), 2, "new-path entry is a hit");

        // A straggler request that read the row before the repoint can
        // serve the old object once (inherent linearization)...
        let served = r.load(id, "old", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(served.parse_game().unwrap().width as i64, old_w);
        // ...but it cannot poison the cache for the new path.
        let served = r.load(id, "new", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(served.parse_game().unwrap().width as i64, new_w);
    }

    /// DEV-3002: failed rows load uncached. A failed native game's
    /// object can be a partial prefix that a later re-archive
    /// overwrites at the SAME `.failed` key (the same-key overwrite
    /// this test models is the still-failed re-archive — DEV-3005),
    /// and the cache cannot tell same-path bytes apart — so a
    /// failed-era fetch must never seed an entry, and the finished-era
    /// load fetches fresh bytes.
    #[tokio::test]
    async fn uncached_load_never_seeds_the_cache() {
        let store = Arc::new(InMemoryObjectStore::default());
        let id = Uuid::new_v4();
        // Two objects whose headers differ in a visible way (Width): the
        // partial prefix and the complete re-archive, at the SAME key —
        // the still-failed re-archive (a `.failed` key is deterministic
        // per era; a finished row's canonical key is a different path, so
        // its bytes cannot go stale under it).
        let failed_era = fx::v1_archive("eeeeeeee-5555-5555-5555-555555555555");
        let finished_era = {
            let json = zstd::decode_all(failed_era.as_slice()).unwrap();
            let mut value: serde_json::Value = serde_json::from_slice(&json).unwrap();
            value["game"]["Width"] = serde_json::json!(19);
            let text = serde_json::to_vec(&value).unwrap();
            zstd::stream::encode_all(text.as_slice(), 3).unwrap()
        };
        let width_of = |bytes: &[u8]| {
            let json = zstd::decode_all(bytes).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
            value["game"]["Width"].as_i64().unwrap()
        };
        let (failed_w, finished_w) = (width_of(&failed_era), width_of(&finished_era));
        assert_ne!(failed_w, finished_w);
        store.put("same", failed_era).await.unwrap();

        let r = reader(store.clone(), DEFAULT_ARCHIVE_CACHE_MAX_BYTES);
        // The failed row: serves the object that exists right now...
        let served = r
            .load_uncached(id, "same", ArchiveRowKind::Play)
            .await
            .unwrap();
        assert_eq!(served.parse_game().unwrap().width as i64, failed_w);
        // ...and seeds nothing — that is the whole rule.
        assert!(!r.cached(id), "a failed-era fetch is never cached");

        // The re-archive overwrites the same key with the complete object.
        store.put("same", finished_era).await.unwrap();

        // The finished row: the cached load cannot hit a failed-era entry
        // (there is none) and re-fetches the new bytes.
        let served = r.load(id, "same", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(served.parse_game().unwrap().width as i64, finished_w);
        assert_eq!(store.get_count(), 2, "the finished load re-fetched");
        // And from here the entry is a normal cache hit.
        r.load(id, "same", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(store.get_count(), 2, "the finished entry is now a hit");
    }

    #[tokio::test]
    async fn zero_cap_disables_caching_but_still_serves() {
        let store = Arc::new(InMemoryObjectStore::default());
        store
            .put("z", fx::v1_archive("bbbbbbbb-2222-2222-2222-222222222222"))
            .await
            .unwrap();
        let r = reader(store.clone(), 0);
        let id = Uuid::new_v4();
        let first = r.load(id, "z", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(first.frame_count(), 2);
        assert!(r.cache.peek(id, "z").is_none());
        r.load(id, "z", ArchiveRowKind::Play).await.unwrap();
        assert_eq!(store.get_count(), 2, "no cache: every load re-fetches");
    }
}

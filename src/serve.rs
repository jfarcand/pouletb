// SPDX-License-Identifier: Apache-2.0

//! `pouletb serve`: keep one librqbit session running and answer the subset
//! of Transmission's RPC that Radarr and Sonarr use, so they can hand pouletb
//! torrents, follow them and remove them once imported. Torrents survive
//! restarts through librqbit's session file and pouletb's ledger.

use std::{
    collections::{HashMap, hash_map::RandomState},
    convert::Infallible,
    fs,
    hash::BuildHasher,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{CONTENT_TYPE, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Magnet, ManagedTorrent, Session,
    SessionPersistenceConfig, TorrentMetaV1Info, TorrentStatsState, api::TorrentIdOrHash,
    dht::Id20, torrent_from_bytes,
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    signal,
    task::AbortHandle,
    time::{self, MissedTickBehavior},
};

use crate::{
    config::Config,
    ledger::{Entry, Ledger},
    rpc::{self, Ids, RPC_PATH, RPC_VERSION, SESSION_HEADER, Status, TorrentView},
};

/// How often transfer totals, seed goals and the VPN binding are checked.
const TICK: Duration = Duration::from_secs(5);
/// Ticks between ledger writes; seed limits and removals are written at once.
const SAVE_EVERY: u32 = 12;
/// Largest RPC request accepted: a base64 .torrent of a large pack fits.
const MAX_BODY: usize = 32 * 1024 * 1024;

/// A torrent `torrent-add` accepted whose metadata is still being fetched
/// (magnet links) or read: it has no session torrent yet.
struct Pending {
    name: String,
    download_dir: PathBuf,
    error: Option<String>,
    task: Option<AbortHandle>,
}

/// A `torrent-add` source.
enum Source {
    Bytes(Bytes),
    Magnet(String),
    Url(String),
}

impl Source {
    fn add(&self) -> AddTorrent<'_> {
        match self {
            Self::Bytes(b) => AddTorrent::from_bytes(b.clone()),
            Self::Magnet(u) | Self::Url(u) => AddTorrent::from_url(u.as_str()),
        }
    }
}

/// The interface range or name the config asked for, and the interface it
/// resolved to at startup.
pub struct Binding {
    pub wanted: String,
    pub bound: String,
}

struct Daemon {
    session: Arc<Session>,
    download_dir: PathBuf,
    /// The ratio that stops torrents in global limit mode; None = never.
    session_ratio: Option<f64>,
    extra_trackers: Vec<String>,
    force_tracker_interval: Option<Duration>,
    session_id: HeaderValue,
    pending: Mutex<HashMap<Id20, Pending>>,
    ledger: Mutex<Ledger>,
    /// librqbit's uploaded count per torrent at the last tick; it restarts
    /// from zero on pause and on every run, so the ledger adds the deltas.
    last_uploaded: Mutex<HashMap<Id20, u64>>,
    /// The id for the next torrent. librqbit's own pick with a session file
    /// is "highest saved id + 1", and a torrent is saved only once added, so
    /// two adds close together get the same id and the second is answered
    /// with the first torrent. pouletb hands out ids itself instead.
    next_id: AtomicUsize,
}

/// A poisoned lock only means another request failed mid-update; the maps
/// stay usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub async fn run(
    config: &Config,
    download_dir: PathBuf,
    binding: Option<Binding>,
) -> anyhow::Result<()> {
    let (daemon, listener) = start(config, download_dir).await?;
    eprintln!(
        "serving Transmission RPC on http://{}{RPC_PATH}, downloading into {}",
        listener.local_addr()?,
        daemon.download_dir.display()
    );

    let result = tokio::select! {
        r = daemon.clone().accept(listener) => r,
        r = daemon.clone().tick_forever(binding) => r,
        r = shutdown() => r,
    };
    let saved = lock(&daemon.ledger).save_if_dirty();
    if let Err(e) = saved {
        eprintln!("{e:#}");
    }
    daemon.session.stop().await;
    result
}

/// Open the persistent session and the RPC listener.
async fn start(
    config: &Config,
    download_dir: PathBuf,
) -> anyhow::Result<(Arc<Daemon>, TcpListener)> {
    let state_dir = config
        .state_dir()
        .context("cannot find a home directory; set serve.state_dir in the config")?;
    let session_dir = state_dir.join("session");
    fs::create_dir_all(&session_dir)
        .with_context(|| format!("cannot create {}", session_dir.display()))?;

    let mut opts = config.session_options()?;
    opts.persistence = Some(SessionPersistenceConfig::Json {
        folder: Some(session_dir),
    });
    opts.fastresume = true;
    let session = Session::new_with_opts(download_dir.clone(), opts)
        .await
        .context("cannot start torrent session")?;

    let listen = config.serve.listen;
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    if !listen.ip().is_loopback() {
        eprintln!("warning: {listen} is reachable from the network, and the RPC has no password");
    }

    let next_id =
        session.with_torrents(|torrents| torrents.map(|(id, _)| id + 1).max().unwrap_or(0));
    let daemon = Arc::new(Daemon {
        session,
        download_dir,
        session_ratio: config.serve_seed_ratio(),
        extra_trackers: config.trackers.extra.clone(),
        force_tracker_interval: config.trackers.force_interval_secs.map(Duration::from_secs),
        session_id: HeaderValue::from_str(&new_session_id())?,
        pending: Mutex::new(HashMap::new()),
        ledger: Mutex::new(Ledger::load(&state_dir.join("ledger.json"))?),
        last_uploaded: Mutex::new(HashMap::new()),
        next_id: AtomicUsize::new(next_id),
    });
    Ok((daemon, listener))
}

/// A random token for Transmission's CSRF header, without a dependency.
fn new_session_id() -> String {
    let a = RandomState::new().hash_one(0u8);
    let b = RandomState::new().hash_one(1u8);
    format!("{a:016x}{b:016x}")
}

async fn shutdown() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use signal::unix::{SignalKind, signal as unix_signal};
        // launchd and systemd stop services with SIGTERM.
        let mut term = unix_signal(SignalKind::terminate())?;
        tokio::select! {
            r = signal::ctrl_c() => r?,
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    signal::ctrl_c().await?;
    eprintln!("stopping");
    Ok(())
}

impl Daemon {
    async fn accept(self: Arc<Self>, listener: TcpListener) -> anyhow::Result<()> {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                // Out of file descriptors and the like: transient, keep serving.
                Err(e) => {
                    eprintln!("RPC accept failed: {e}");
                    time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let daemon = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| {
                    let daemon = daemon.clone();
                    async move { Ok::<_, Infallible>(daemon.http(req).await) }
                });
                if let Err(e) = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                {
                    tracing::debug!("RPC connection: {e}");
                }
            });
        }
    }

    async fn http(self: &Arc<Self>, req: Request<Incoming>) -> Response<Full<Bytes>> {
        if req.uri().path() != RPC_PATH {
            return reply(StatusCode::NOT_FOUND, "text/plain", "not found\n");
        }
        // Transmission's handshake: no or a stale token gets a 409 carrying
        // the current one, whatever the method; clients retry with it.
        if req.headers().get(SESSION_HEADER) != Some(&self.session_id) {
            let mut r = reply(StatusCode::CONFLICT, "text/plain", "409: Conflict\n");
            r.headers_mut()
                .insert(SESSION_HEADER, self.session_id.clone());
            return r;
        }
        if req.method() != Method::POST {
            return reply(StatusCode::METHOD_NOT_ALLOWED, "text/plain", "use POST\n");
        }
        let body = match Limited::new(req.into_body(), MAX_BODY).collect().await {
            Ok(body) => body.to_bytes(),
            Err(e) => return reply(StatusCode::BAD_REQUEST, "text/plain", format!("{e}\n")),
        };
        let request: rpc::Request = match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => return reply(StatusCode::BAD_REQUEST, "text/plain", format!("{e}\n")),
        };
        let response = match self.call(&request.method, &request.arguments).await {
            Ok(arguments) => rpc::Response {
                result: "success".to_owned(),
                arguments,
                tag: request.tag,
            },
            Err(e) => {
                eprintln!("{}: {e:#}", request.method);
                rpc::Response {
                    result: format!("{e:#}"),
                    arguments: json!({}),
                    tag: request.tag,
                }
            }
        };
        match serde_json::to_vec(&response) {
            Ok(json) => reply(StatusCode::OK, "application/json", json),
            Err(e) => reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                "text/plain",
                format!("{e}\n"),
            ),
        }
    }

    async fn call(self: &Arc<Self>, method: &str, args: &Value) -> anyhow::Result<Value> {
        match method {
            "session-get" => Ok(self.session_get()),
            "torrent-get" => self.torrent_get(args),
            "torrent-add" => self.torrent_add(args).await,
            "torrent-set" => self.torrent_set(args),
            "torrent-remove" => self.torrent_remove(args).await,
            // Every torrent downloads at once: there is no queue to reorder.
            "queue-move-top" | "queue-move-up" | "queue-move-down" | "queue-move-bottom" => {
                Ok(json!({}))
            }
            _ => bail!("method name not recognized"),
        }
    }

    fn session_get(&self) -> Value {
        json!({
            "version": rpc::version_string(),
            "rpc-version": RPC_VERSION,
            "rpc-version-minimum": 1,
            "download-dir": self.download_dir.to_string_lossy(),
            "seedRatioLimit": self.session_ratio.unwrap_or(0.0),
            "seedRatioLimited": self.session_ratio.is_some(),
            "idle-seeding-limit": 0,
            "idle-seeding-limit-enabled": false,
        })
    }

    fn handles(&self) -> Vec<Arc<ManagedTorrent>> {
        self.session
            .with_torrents(|torrents| torrents.map(|(_, h)| h.clone()).collect())
    }

    fn view(handle: &ManagedTorrent, entry: Entry) -> TorrentView {
        let stats = handle.stats();
        let (file_count, folder) = handle
            .with_metadata(|m| (m.file_infos.len(), is_folder(m.info.info())))
            .unwrap_or_default();
        // A folder torrent was added into <download-dir>/<name>.
        let output = handle.output_folder();
        let download_dir = if folder {
            output.parent().unwrap_or(output)
        } else {
            output
        };
        let activity = match stats.state {
            TorrentStatsState::Initializing { .. } => Status::Check,
            TorrentStatsState::Live if stats.finished => Status::Seeding,
            TorrentStatsState::Live => Status::Downloading,
            TorrentStatsState::Paused | TorrentStatsState::Error => Status::Stopped,
        };
        let (rate_download, rate_upload) = stats.live.as_ref().map_or((0, 0), |l| {
            (l.download_speed.as_bytes(), l.upload_speed.as_bytes())
        });
        TorrentView {
            id: Some(handle.id()),
            hash: handle.info_hash(),
            name: handle
                .name()
                .unwrap_or_else(|| handle.info_hash().as_string()),
            download_dir: download_dir.to_string_lossy().into_owned(),
            total_size: stats.total_bytes,
            left_until_done: stats.total_bytes.saturating_sub(stats.progress_bytes),
            status: activity,
            error: stats.error,
            uploaded_ever: entry.uploaded_ever,
            downloaded_ever: stats.progress_bytes,
            rate_download,
            rate_upload,
            seconds_downloading: entry.seconds_downloading,
            seconds_seeding: entry.seconds_seeding,
            limits: entry.limits,
            file_count,
        }
    }

    /// Every torrent: those in the session, then the ones still resolving.
    fn views(&self) -> Vec<TorrentView> {
        let handles = self.handles();
        let ledger = lock(&self.ledger);
        let mut views: Vec<TorrentView> = handles
            .iter()
            .map(|h| Self::view(h, ledger.get(&h.info_hash())))
            .collect();
        let pending = lock(&self.pending);
        for (hash, p) in pending.iter() {
            // Briefly in both while a finished add hands over to the session.
            if views.iter().any(|v| v.hash == *hash) {
                continue;
            }
            let entry = ledger.get(hash);
            views.push(TorrentView {
                id: None,
                hash: *hash,
                name: p.name.clone(),
                download_dir: p.download_dir.to_string_lossy().into_owned(),
                total_size: 0,
                left_until_done: 0,
                status: Status::Downloading,
                error: p.error.clone(),
                uploaded_ever: 0,
                downloaded_ever: 0,
                rate_download: 0,
                rate_upload: 0,
                seconds_downloading: 0,
                seconds_seeding: 0,
                limits: entry.limits,
                file_count: 0,
            });
        }
        views
    }

    fn torrent_get(&self, args: &Value) -> anyhow::Result<Value> {
        let ids = Ids::parse(args)?;
        let fields: Vec<String> = serde_json::from_value(
            args.get("fields")
                .cloned()
                .context("torrent-get needs fields")?,
        )
        .context("fields must be a list of names")?;
        let torrents: Vec<Value> = self
            .views()
            .iter()
            .filter(|v| ids.matches(v.id, &v.hash))
            .map(|v| Value::Object(v.fields(&fields)))
            .collect();
        Ok(json!({ "torrents": torrents }))
    }

    async fn torrent_add(self: &Arc<Self>, args: &Value) -> anyhow::Result<Value> {
        let download_dir = match args.get("download-dir").and_then(Value::as_str) {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => self.download_dir.clone(),
        };
        if !download_dir.is_absolute() {
            bail!(
                "download-dir {} is not an absolute path",
                download_dir.display()
            );
        }
        let paused = args.get("paused").and_then(Value::as_bool).unwrap_or(false);

        let source = if let Some(meta) = args.get("metainfo").and_then(Value::as_str) {
            Source::Bytes(
                BASE64
                    .decode(meta.trim())
                    .context("metainfo is not valid base64")?
                    .into(),
            )
        } else if let Some(name) = args.get("filename").and_then(Value::as_str) {
            if name.starts_with("magnet:") {
                Source::Magnet(name.to_owned())
            } else if name.starts_with("http://") || name.starts_with("https://") {
                Source::Url(name.to_owned())
            } else {
                bail!("filename must be a magnet link or an http(s) URL");
            }
        } else {
            bail!("torrent-add needs filename or metainfo");
        };

        let (hash, name) = match &source {
            Source::Bytes(bytes) => {
                let meta = torrent_from_bytes(bytes).context("metainfo is not a torrent")?;
                let name = meta
                    .info
                    .data
                    .name
                    .as_ref()
                    .map(|n| String::from_utf8_lossy(n.as_ref()).into_owned());
                (meta.info_hash, name)
            }
            Source::Magnet(link) => {
                let magnet = Magnet::parse(link)?;
                let hash = magnet
                    .as_id20()
                    .context("magnet link has no BitTorrent v1 info hash")?;
                (hash, magnet.name)
            }
            // The hash is in the file behind the URL: fetch it and add now.
            Source::Url(_) => {
                let handle = self.add_resolved(&source, &download_dir, paused).await?;
                return Ok(json!({ "torrent-added": added(&handle) }));
            }
        };

        if let Some(handle) = self.handles().iter().find(|h| h.info_hash() == hash) {
            return Ok(json!({ "torrent-duplicate": added(handle) }));
        }
        let name = name.unwrap_or_else(|| hash.as_string());
        {
            let mut pending = lock(&self.pending);
            if pending.contains_key(&hash) {
                return Ok(
                    json!({ "torrent-duplicate": { "hashString": hash.as_string(), "name": name } }),
                );
            }
            pending.insert(
                hash,
                Pending {
                    name: name.clone(),
                    download_dir: download_dir.clone(),
                    error: None,
                    task: None,
                },
            );
        }

        let daemon = self.clone();
        let task = tokio::spawn(async move {
            let result = daemon.add_resolved(&source, &download_dir, paused).await;
            let mut pending = lock(&daemon.pending);
            match result {
                Ok(_) => {
                    pending.remove(&hash);
                }
                Err(e) => {
                    eprintln!("cannot add {}: {e:#}", hash.as_string());
                    if let Some(p) = pending.get_mut(&hash) {
                        p.error = Some(format!("{e:#}"));
                    }
                }
            }
        });
        if let Some(p) = lock(&self.pending).get_mut(&hash) {
            p.task = Some(task.abort_handle());
        }
        Ok(json!({ "torrent-added": { "hashString": hash.as_string(), "name": name } }))
    }

    /// Resolve the torrent's metadata (a magnet link waits for peers here),
    /// then add it where Transmission would put it: a single-file torrent
    /// straight into `download_dir`, a folder into `download_dir/<name>`.
    async fn add_resolved(
        &self,
        source: &Source,
        download_dir: &Path,
        paused: bool,
    ) -> anyhow::Result<Arc<ManagedTorrent>> {
        let list_only = AddTorrentOptions {
            list_only: true,
            ..Default::default()
        };
        let AddTorrentResponse::ListOnly(listed) = self
            .session
            .add_torrent(source.add(), Some(list_only))
            .await?
        else {
            bail!("the session added a torrent it was asked only to list");
        };

        let output = if is_folder(listed.info.info()) {
            let name = listed.info.name().context("folder torrent has no name")?;
            if Path::new(name.as_ref()).components().count() != 1
                || Path::new(name.as_ref()).file_name().is_none()
            {
                bail!("torrent name {name:?} is not a plain folder name");
            }
            download_dir.join(name.as_ref())
        } else {
            download_dir.to_path_buf()
        };

        // A .torrent file brings its own trackers; a resolved magnet's bytes do not.
        let mut trackers = match source {
            Source::Magnet(link) => Magnet::parse(link)?.trackers,
            Source::Bytes(_) | Source::Url(_) => Vec::new(),
        };
        trackers.extend(self.extra_trackers.iter().cloned());
        let opts = AddTorrentOptions {
            paused,
            // Resume into files already there, as Transmission does.
            overwrite: true,
            output_folder: Some(output.to_string_lossy().into_owned()),
            trackers: (!trackers.is_empty()).then_some(trackers),
            force_tracker_interval: self.force_tracker_interval,
            initial_peers: (!listed.seen_peers.is_empty()).then(|| listed.seen_peers.clone()),
            preferred_id: Some(self.next_id.fetch_add(1, Ordering::Relaxed)),
            ..Default::default()
        };
        match self
            .session
            .add_torrent(AddTorrent::from_bytes(listed.torrent_bytes), Some(opts))
            .await?
        {
            AddTorrentResponse::Added(_, h) | AddTorrentResponse::AlreadyManaged(_, h) => {
                if h.info_hash() != listed.info_hash {
                    bail!(
                        "the session answered adding {} with {}",
                        listed.info_hash.as_string(),
                        h.info_hash().as_string()
                    );
                }
                eprintln!(
                    "added {} into {}",
                    h.name().unwrap_or_default(),
                    output.display()
                );
                Ok(h)
            }
            AddTorrentResponse::ListOnly(_) => bail!("the session only listed the torrent"),
        }
    }

    fn torrent_set(&self, args: &Value) -> anyhow::Result<Value> {
        // Reject bad values before touching any torrent.
        rpc::SeedLimits::default().apply(args)?;
        let ids = Ids::parse(args)?;
        let mut hashes: Vec<Id20> = self
            .handles()
            .iter()
            .filter(|h| ids.matches(Some(h.id()), &h.info_hash()))
            .map(|h| h.info_hash())
            .collect();
        hashes.extend(lock(&self.pending).keys().filter(|h| ids.matches(None, h)));
        let mut ledger = lock(&self.ledger);
        for hash in hashes {
            let mut limits = ledger.get(&hash).limits;
            limits.apply(args)?;
            ledger.update(&hash, |e| e.limits = limits);
        }
        ledger.save_if_dirty()?;
        Ok(json!({}))
    }

    async fn torrent_remove(&self, args: &Value) -> anyhow::Result<Value> {
        let ids = Ids::parse(args)?;
        // Transmission removes every torrent when ids is absent; refusing is safer.
        if ids == Ids::All {
            bail!("torrent-remove needs ids");
        }
        let delete = args
            .get("delete-local-data")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let cancelled: Vec<Id20> = {
            let mut pending = lock(&self.pending);
            let hashes: Vec<Id20> = pending
                .keys()
                .filter(|h| ids.matches(None, h))
                .copied()
                .collect();
            for hash in &hashes {
                if let Some(task) = pending.remove(hash).and_then(|p| p.task) {
                    task.abort();
                }
            }
            hashes
        };
        for hash in &cancelled {
            lock(&self.ledger).remove(hash);
        }

        for handle in self.handles() {
            let hash = handle.info_hash();
            if !ids.matches(Some(handle.id()), &hash) {
                continue;
            }
            let name = handle.name().unwrap_or_else(|| hash.as_string());
            self.session
                .delete(TorrentIdOrHash::Id(handle.id()), delete)
                .await
                .with_context(|| format!("cannot remove {name}"))?;
            lock(&self.ledger).remove(&hash);
            lock(&self.last_uploaded).remove(&hash);
            let files = if delete { " and its files" } else { "" };
            eprintln!("removed {name}{files}");
        }
        lock(&self.ledger).save_if_dirty()?;
        Ok(json!({}))
    }

    async fn tick_forever(self: Arc<Self>, binding: Option<Binding>) -> anyhow::Result<()> {
        let mut interval = time::interval(TICK);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut ticks: u32 = 0;
        loop {
            interval.tick().await;
            if let Some(b) = &binding {
                check_binding(b)?;
            }
            self.tick().await;
            ticks = ticks.wrapping_add(1);
            if ticks.is_multiple_of(SAVE_EVERY) {
                let saved = lock(&self.ledger).save_if_dirty();
                if let Err(e) = saved {
                    eprintln!("{e:#}");
                }
            }
        }
    }

    /// Add up transfer totals and stop torrents that have seeded enough.
    async fn tick(&self) {
        let secs = TICK.as_secs();
        let mut done = Vec::new();
        {
            let mut ledger = lock(&self.ledger);
            let mut last = lock(&self.last_uploaded);
            for handle in self.handles() {
                let stats = handle.stats();
                let hash = handle.info_hash();
                let seen = last.entry(hash).or_insert(0);
                let delta = stats
                    .uploaded_bytes
                    .checked_sub(*seen)
                    .unwrap_or(stats.uploaded_bytes);
                *seen = stats.uploaded_bytes;
                let live = matches!(stats.state, TorrentStatsState::Live);
                ledger.update(&hash, |e| {
                    e.uploaded_ever += delta;
                    match (live, stats.finished) {
                        (true, true) => e.seconds_seeding += secs,
                        (true, false) => e.seconds_downloading += secs,
                        (false, _) => {}
                    }
                });
                let entry = ledger.get(&hash);
                let ratio = entry.uploaded_ever as f64 / stats.total_bytes.max(1) as f64;
                if live
                    && stats.finished
                    && entry
                        .limits
                        .reached(self.session_ratio, ratio, entry.seconds_seeding)
                {
                    done.push((handle, ratio));
                }
            }
        }
        for (handle, ratio) in done {
            let name = handle.name().unwrap_or_default();
            match self.session.pause(&handle).await {
                Ok(()) => eprintln!("{name}: complete, seeded to ratio {ratio:.2}, stopped"),
                Err(e) => eprintln!("cannot stop {name}: {e:#}"),
            }
        }
    }
}

/// Exit when the VPN interface the session is bound to is gone or renamed:
/// librqbit keeps the name it bound at startup, so a reconnect that hands out
/// another `utunN` would stall every torrent. The service manager restarts
/// pouletb, which binds again or refuses to start while the VPN is down.
fn check_binding(binding: &Binding) -> anyhow::Result<()> {
    let mut probe = Config {
        bind_interface: Some(binding.wanted.clone()),
        ..Config::default()
    };
    match probe.resolve_bind_interface() {
        Ok(Some((name, _))) if name == binding.bound => Ok(()),
        Ok(Some((name, _))) => bail!(
            "bind_interface {} moved from {} to {name}; exiting so pouletb restarts bound to it",
            binding.wanted,
            binding.bound
        ),
        Ok(None) => Ok(()),
        Err(e) => Err(e.context("the VPN went away; exiting rather than seed without it")),
    }
}

/// Whether a torrent is a folder (an info dict with a `files` list, even of
/// one file) rather than a single file. librqbit only adds a folder for two
/// files or more; Transmission, and the clients reading `downloadDir/name`,
/// go by this form.
const fn is_folder<B>(info: &TorrentMetaV1Info<B>) -> bool {
    info.files.is_some()
}

fn added(handle: &ManagedTorrent) -> Value {
    json!({
        "id": handle.id(),
        "hashString": handle.info_hash().as_string(),
        "name": handle.name().unwrap_or_default(),
    })
}

fn reply(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<Bytes>,
) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(body.into()));
    *r.status_mut() = status;
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    r
}

#[cfg(test)]
mod tests {
    use std::{env, process};

    use librqbit::{CreateTorrentOptions, create_torrent, spawn_utils::BlockingSpawner};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };

    use super::*;

    /// Radarr's `torrent-get` field list (TransmissionProxy.GetTorrentStatus).
    const RADARR_FIELDS: [&str; 21] = [
        "id",
        "hashString",
        "name",
        "downloadDir",
        "totalSize",
        "leftUntilDone",
        "isFinished",
        "eta",
        "status",
        "secondsDownloading",
        "secondsSeeding",
        "errorString",
        "uploadedEver",
        "downloadedEver",
        "seedRatioLimit",
        "seedRatioMode",
        "seedIdleLimit",
        "seedIdleMode",
        "fileCount",
        "file-count",
        "labels",
    ];

    struct Client {
        http: reqwest::Client,
        url: String,
        session_id: String,
    }

    impl Client {
        async fn call(&self, method: &str, arguments: Value) -> Value {
            self.http
                .post(&self.url)
                .header(SESSION_HEADER, &self.session_id)
                .json(&json!({ "method": method, "arguments": arguments }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        }

        async fn ok(&self, method: &str, arguments: Value) -> Value {
            let r = self.call(method, arguments).await;
            assert_eq!(r["result"], "success", "{method}: {r}");
            r["arguments"].clone()
        }

        async fn torrents(&self) -> Vec<Value> {
            let r = self
                .ok("torrent-get", json!({ "fields": RADARR_FIELDS }))
                .await;
            r["torrents"].as_array().unwrap().clone()
        }
    }

    async fn torrent_file(path: &Path) -> String {
        let spawner = BlockingSpawner::new(1);
        let created = create_torrent(path, CreateTorrentOptions::default(), &spawner)
            .await
            .unwrap();
        BASE64.encode(created.as_bytes().unwrap())
    }

    /// Peers keep asking for torrents that are gone. librqbit must hang up on
    /// them: it used to leave their sockets open until none were left for the RPC.
    #[tokio::test(flavor = "multi_thread")]
    async fn refused_peers_are_hung_up_on() {
        const PEERS: usize = 150;
        let root = env::temp_dir().join(format!("pouletb-peers-{}", process::id()));
        let mut config: Config = serde_json::from_value(json!({
            "listen": { "port": 0, "upnp": false },
            "dht": { "enabled": false },
            "local_discovery": false,
            "serve": { "listen": "127.0.0.1:0", "state_dir": root.join("state") },
        }))
        .unwrap();
        config.trackers.enabled = false;
        let cap = config.listen.max_pending_handshakes;
        let (daemon, _rpc) = start(&config, root.join("downloads")).await.unwrap();
        let port = daemon.session.listen_addr().unwrap().port();

        let mut handshake = b"\x13BitTorrent protocol".to_vec();
        handshake.extend([0; 8]);
        handshake.extend([0xab; 20]); // a torrent the session does not have
        handshake.extend(b"-XX0000-abcdefghijkl");

        let mut peers = Vec::new();
        for _ in 0..PEERS {
            peers.push(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        }
        // Over a network the handshakes arrive after the connections do.
        time::sleep(Duration::from_millis(300)).await;
        for peer in &mut peers {
            // Fails if the listener is gone; the checks below say so.
            let _ = peer.write_all(&handshake).await;
        }
        time::sleep(Duration::from_secs(2)).await;
        let mut open = 0;
        for peer in &mut peers {
            let read = time::timeout(Duration::from_millis(20), peer.read(&mut [0; 1])).await;
            open += usize::from(read.is_err());
        }
        assert!(
            open <= cap,
            "{open} of {PEERS} refused peers still connected"
        );
        assert!(cap < PEERS, "the cap is not exercised");
        TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("the listener survives a full queue");

        daemon.session.stop().await;
        fs::remove_dir_all(&root).unwrap();
    }

    /// Radarr's whole conversation with a Transmission client, against a real
    /// session: handshake, add (a single file and a folder), progress,
    /// stop once seeded, removal. Data is already on disk, so nothing goes
    /// to the network.
    #[tokio::test(flavor = "multi_thread")]
    async fn radarr_conversation() {
        let root = env::temp_dir().join(format!("pouletb-serve-{}", process::id()));
        let downloads = root.join("downloads");
        fs::create_dir_all(downloads.join("Pack")).unwrap();
        fs::write(downloads.join("Movie.2026.mkv"), vec![7u8; 300_000]).unwrap();
        fs::write(downloads.join("Pack").join("a.mkv"), vec![1u8; 200_000]).unwrap();
        fs::create_dir_all(downloads.join("Solo")).unwrap();
        fs::write(
            downloads.join("Solo").join("Solo.2026.mkv"),
            vec![3u8; 100_000],
        )
        .unwrap();
        fs::write(
            downloads.join("Pack").join("a.srt"),
            b"1\n00:00 --> 00:01\nhi\n",
        )
        .unwrap();
        let single = torrent_file(&downloads.join("Movie.2026.mkv")).await;
        let pack = torrent_file(&downloads.join("Pack")).await;
        let solo = torrent_file(&downloads.join("Solo")).await;

        let mut config: Config = serde_json::from_value(json!({
            "listen": { "enabled": false, "upnp": false },
            "dht": { "enabled": false },
            "local_discovery": false,
            "serve": { "listen": "127.0.0.1:0", "state_dir": root.join("state") },
        }))
        .unwrap();
        config.trackers.enabled = false;
        let (daemon, listener) = start(&config, downloads.clone()).await.unwrap();
        let url = format!("http://{}{RPC_PATH}", listener.local_addr().unwrap());
        tokio::spawn(daemon.clone().accept(listener));
        let http = reqwest::Client::new();

        // Handshake: a bare GET gets a 409 with the session id.
        let first = http.get(&url).send().await.unwrap();
        assert_eq!(first.status(), 409);
        let session_id = first.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
        let client = Client {
            http,
            url,
            session_id,
        };

        let session = client.ok("session-get", Value::Null).await;
        assert!(session["version"].as_str().unwrap().starts_with("3.00 "));
        assert_eq!(
            session["download-dir"],
            downloads.to_string_lossy().as_ref()
        );
        assert_eq!(
            session["seedRatioLimited"], true,
            "share off stops when complete"
        );

        let dir = downloads.to_string_lossy().into_owned();
        let added = client
            .ok(
                "torrent-add",
                json!({ "metainfo": single, "paused": false, "download-dir": dir }),
            )
            .await;
        let single_hash = added["torrent-added"]["hashString"]
            .as_str()
            .unwrap()
            .to_owned();
        client
            .ok(
                "torrent-set",
                // Radarr sends the hash upper-cased, as it computed it.
                json!({ "ids": [single_hash.to_uppercase()], "seedRatioLimit": 0.0, "seedRatioMode": 1 }),
            )
            .await;
        // Two grabs at once, as Radarr does: each must become its own torrent.
        // The second is a folder holding one file: still a folder, as
        // Transmission lays it out.
        tokio::join!(
            client.ok(
                "torrent-add",
                json!({ "metainfo": pack, "download-dir": dir })
            ),
            client.ok("torrent-add", json!({ "metainfo": solo })),
        );
        let dup = client.ok("torrent-add", json!({ "metainfo": pack })).await;
        assert!(dup.get("torrent-duplicate").is_some(), "{dup}");

        // Both verify against the files already there, then seed.
        let mut torrents = Vec::new();
        for _ in 0..300 {
            torrents = client.torrents().await;
            if torrents.len() == 3
                && torrents
                    .iter()
                    .all(|t| t["status"] == Status::Seeding as u8)
            {
                break;
            }
            time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(torrents.len(), 3, "{torrents:?}");
        for t in &torrents {
            assert_eq!(t["leftUntilDone"], 0, "{t}");
            assert_eq!(t["status"], Status::Seeding as u8, "{t}");
            // Radarr imports from downloadDir/name.
            let path =
                Path::new(t["downloadDir"].as_str().unwrap()).join(t["name"].as_str().unwrap());
            assert!(path.exists(), "{} missing for {t}", path.display());
        }
        let single_view = torrents
            .iter()
            .find(|t| t["hashString"] == single_hash.as_str())
            .unwrap();
        assert_eq!(
            single_view["seedRatioMode"], 1,
            "torrent-set reached it: {single_view}"
        );
        let solo_view = torrents.iter().find(|t| t["name"] == "Solo").unwrap();
        assert_eq!(solo_view["downloadDir"], dir.as_str(), "{solo_view}");
        let pack_view = torrents.iter().find(|t| t["name"] == "Pack").unwrap();
        assert_eq!(
            pack_view["downloadDir"],
            dir.as_str(),
            "the folder's parent, not the folder"
        );
        assert_eq!(pack_view["file-count"], 2);

        // share is off: one tick stops both, and Radarr sees them finished.
        daemon.tick().await;
        for t in client.torrents().await {
            assert_eq!(t["status"], Status::Stopped as u8, "{t}");
            assert_eq!(t["isFinished"], true, "{t}");
        }

        let refused = client
            .call("torrent-remove", json!({ "delete-local-data": true }))
            .await;
        assert_ne!(
            refused["result"], "success",
            "removing everything needs ids"
        );
        assert_ne!(
            client.call("session-close", Value::Null).await["result"],
            "success"
        );

        client
            .ok(
                "torrent-remove",
                json!({ "ids": [single_hash], "delete-local-data": false }),
            )
            .await;
        assert_eq!(client.torrents().await.len(), 2);
        assert!(
            downloads.join("Movie.2026.mkv").exists(),
            "kept without delete-local-data"
        );

        let pack_hash = pack_view["hashString"].as_str().unwrap();
        client
            .ok(
                "torrent-remove",
                json!({ "ids": [pack_hash], "delete-local-data": true }),
            )
            .await;
        assert_eq!(client.torrents().await.len(), 1);
        assert!(
            !downloads.join("Pack").exists(),
            "files and their folder deleted"
        );

        let solo_hash = solo_view["hashString"].as_str().unwrap();
        client
            .ok(
                "torrent-remove",
                json!({ "ids": [solo_hash], "delete-local-data": true }),
            )
            .await;
        assert_eq!(client.torrents().await, Vec::<Value>::new());
        assert!(!downloads.join("Solo").exists());

        daemon.session.stop().await;
        fs::remove_dir_all(&root).unwrap();
    }
}

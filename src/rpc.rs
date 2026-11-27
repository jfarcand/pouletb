// SPDX-License-Identifier: Apache-2.0

//! Transmission RPC wire types for `pouletb serve`, and the mapping from what
//! pouletb knows about a torrent to Transmission's torrent fields. Only the
//! subset Radarr, Sonarr and Prowlarr use; pure, so it is tested without a
//! session.

use std::str::FromStr;

use anyhow::{Context, bail};
use librqbit::dht::Id20;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Where Transmission serves its RPC, and where clients look by default.
pub const RPC_PATH: &str = "/transmission/rpc";

/// Transmission's CSRF token header: a request without the current value
/// gets a 409 carrying it, and the client retries with it.
pub const SESSION_HEADER: &str = "X-Transmission-Session-Id";

/// Transmission 3.00's RPC version. Reporting 4.x would make Radarr and Sonarr
/// track their category as a torrent label; with 3.x they put it in the path
/// (`download-dir/<category>`), which pouletb keeps without extra state.
pub const RPC_VERSION: u32 = 16;

/// The `version` reported to clients. Radarr reads the first bare number,
/// requiring at least 2.40 and switching to labels from 4.0.
pub fn version_string() -> String {
    format!("3.00 (pouletb {})", env!("CARGO_PKG_VERSION"))
}

#[derive(Deserialize)]
pub struct Request {
    pub method: String,
    #[serde(default)]
    pub arguments: Value,
    pub tag: Option<Value>,
}

#[derive(Serialize)]
pub struct Response {
    /// "success", or the error message.
    pub result: String,
    pub arguments: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<Value>,
}

/// Transmission's `tr_torrent_activity` values that pouletb reports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Stopped = 0,
    Check = 2,
    Downloading = 4,
    Seeding = 6,
}

/// The torrents a request's `ids` argument names.
#[derive(PartialEq, Eq, Debug)]
pub enum Ids {
    /// `ids` absent, null or "recently-active": every torrent.
    All,
    Some(Vec<Selector>),
}

#[derive(PartialEq, Eq, Debug)]
pub enum Selector {
    Id(usize),
    Hash(Id20),
}

impl Ids {
    pub fn parse(arguments: &Value) -> anyhow::Result<Self> {
        let one = |v: &Value| -> anyhow::Result<Selector> {
            match v {
                Value::Number(n) => {
                    let id = n
                        .as_u64()
                        .with_context(|| format!("invalid torrent id {n}"))?;
                    Ok(Selector::Id(usize::try_from(id)?))
                }
                Value::String(s) => Id20::from_str(s)
                    .map(Selector::Hash)
                    .map_err(|e| anyhow::anyhow!("invalid torrent hash {s:?}: {e}")),
                other => bail!("invalid torrent id {other}"),
            }
        };
        match arguments.get("ids") {
            None | Some(Value::Null) => Ok(Self::All),
            Some(Value::String(s)) if s == "recently-active" => Ok(Self::All),
            Some(Value::Array(list)) => {
                Ok(Self::Some(list.iter().map(one).collect::<Result<_, _>>()?))
            }
            Some(single) => Ok(Self::Some(vec![one(single)?])),
        }
    }

    pub fn matches(&self, id: Option<usize>, hash: &Id20) -> bool {
        match self {
            Self::All => true,
            Self::Some(list) => list.iter().any(|s| match s {
                Selector::Id(want) => id == Some(*want),
                Selector::Hash(want) => want == hash,
            }),
        }
    }
}

/// Transmission's per-torrent limit modes: follow the session's limit, use
/// the torrent's own, or never stop.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum LimitMode {
    #[default]
    Global,
    Single,
    Unlimited,
}

impl LimitMode {
    const fn wire(self) -> u8 {
        match self {
            Self::Global => 0,
            Self::Single => 1,
            Self::Unlimited => 2,
        }
    }

    fn from_wire(v: &Value) -> anyhow::Result<Self> {
        match v.as_u64() {
            Some(0) => Ok(Self::Global),
            Some(1) => Ok(Self::Single),
            Some(2) => Ok(Self::Unlimited),
            _ => bail!("invalid limit mode {v}"),
        }
    }
}

/// When to stop seeding one torrent, as a client sets it with `torrent-set`.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SeedLimits {
    pub ratio_mode: LimitMode,
    pub ratio: f64,
    /// Transmission's idle limit; Radarr and Sonarr use it as a minimum seed
    /// time, so pouletb counts it from completion, idle or not.
    pub idle_mode: LimitMode,
    pub idle_minutes: u64,
}

impl SeedLimits {
    /// Apply `torrent-set`'s seeding arguments, leaving the others unchanged.
    pub fn apply(&mut self, arguments: &Value) -> anyhow::Result<()> {
        if let Some(v) = arguments.get("seedRatioLimit") {
            self.ratio = v
                .as_f64()
                .with_context(|| format!("invalid seedRatioLimit {v}"))?;
        }
        if let Some(v) = arguments.get("seedRatioMode") {
            self.ratio_mode = LimitMode::from_wire(v)?;
        }
        if let Some(v) = arguments.get("seedIdleLimit") {
            self.idle_minutes = v
                .as_u64()
                .with_context(|| format!("invalid seedIdleLimit {v}"))?;
        }
        if let Some(v) = arguments.get("seedIdleMode") {
            self.idle_mode = LimitMode::from_wire(v)?;
        }
        Ok(())
    }

    /// Whether a complete torrent has seeded enough: either goal the client
    /// set for it is met. `session_ratio` (None = no limit) applies only to a
    /// torrent with no goal of its own, so a seed time a tracker requires is
    /// honoured even when the session would stop at once.
    pub fn reached(&self, session_ratio: Option<f64>, ratio: f64, seeding_secs: u64) -> bool {
        let time_goal = (self.idle_mode == LimitMode::Single).then(|| self.idle_minutes * 60);
        let ratio_goal = match self.ratio_mode {
            LimitMode::Global if time_goal.is_none() => session_ratio,
            LimitMode::Global | LimitMode::Unlimited => None,
            LimitMode::Single => Some(self.ratio),
        };
        // Radarr and Sonarr remove a torrent once SecondsSeeding > SeedIdleLimit * 60.
        ratio_goal.is_some_and(|goal| ratio >= goal)
            || time_goal.is_some_and(|goal| seeding_secs > goal)
    }
}

/// Everything pouletb reports about one torrent, before field selection.
pub struct TorrentView {
    /// None while a magnet link is still being resolved: there is no
    /// session torrent, hence no id, yet.
    pub id: Option<usize>,
    pub hash: Id20,
    pub name: String,
    pub download_dir: String,
    pub total_size: u64,
    pub left_until_done: u64,
    pub status: Status,
    pub error: Option<String>,
    pub uploaded_ever: u64,
    pub downloaded_ever: u64,
    pub rate_download: u64,
    pub rate_upload: u64,
    pub seconds_downloading: u64,
    pub seconds_seeding: u64,
    pub limits: SeedLimits,
    pub file_count: usize,
}

impl TorrentView {
    /// Seconds left at the current download rate; -1 when unknown, as in Transmission.
    fn eta(&self) -> i64 {
        if self.status != Status::Downloading || self.rate_download == 0 {
            return -1;
        }
        i64::try_from(self.left_until_done.div_ceil(self.rate_download)).unwrap_or(-1)
    }

    /// The requested fields; names pouletb does not know are left out, as
    /// Transmission does.
    pub fn fields(&self, wanted: &[String]) -> Map<String, Value> {
        let mut out = Map::new();
        for field in wanted {
            let value = match field.as_str() {
                "id" => match self.id {
                    Some(id) => json!(id),
                    None => continue,
                },
                "hashString" => json!(self.hash.as_string()),
                "name" => json!(self.name),
                "downloadDir" => json!(self.download_dir),
                "totalSize" | "sizeWhenDone" => json!(self.total_size),
                "leftUntilDone" => json!(self.left_until_done),
                "percentDone" => json!(if self.total_size == 0 {
                    0.0
                } else {
                    (self.total_size - self.left_until_done) as f64 / self.total_size as f64
                }),
                // Transmission: done, and stopped because a seed limit was met.
                "isFinished" => json!(
                    self.status == Status::Stopped
                        && self.left_until_done == 0
                        && self.total_size > 0
                ),
                "eta" => json!(self.eta()),
                "status" => json!(self.status as u8),
                "error" => json!(u8::from(self.error.is_some()) * 3),
                "errorString" => json!(self.error.as_deref().unwrap_or_default()),
                "uploadedEver" => json!(self.uploaded_ever),
                "downloadedEver" => json!(self.downloaded_ever),
                "uploadRatio" => json!(if self.downloaded_ever == 0 {
                    0.0
                } else {
                    self.uploaded_ever as f64 / self.downloaded_ever as f64
                }),
                "rateDownload" => json!(self.rate_download),
                "rateUpload" => json!(self.rate_upload),
                "secondsDownloading" => json!(self.seconds_downloading),
                "secondsSeeding" => json!(self.seconds_seeding),
                "seedRatioLimit" => json!(self.limits.ratio),
                "seedRatioMode" => json!(self.limits.ratio_mode.wire()),
                "seedIdleLimit" => json!(self.limits.idle_minutes),
                "seedIdleMode" => json!(self.limits.idle_mode.wire()),
                "file-count" | "fileCount" => json!(self.file_count),
                "labels" => json!([]),
                _ => continue,
            };
            out.insert(field.clone(), value);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "c9e15763f722f23e98a29decdfae341b98d53056";

    fn view(status: Status, left: u64) -> TorrentView {
        TorrentView {
            id: Some(3),
            hash: Id20::from_str(HASH).unwrap(),
            name: "Movie (2026)".into(),
            download_dir: "/data/radarr".into(),
            total_size: 1000,
            left_until_done: left,
            status,
            error: None,
            uploaded_ever: 500,
            downloaded_ever: 1000,
            rate_download: 100,
            rate_upload: 0,
            seconds_downloading: 10,
            seconds_seeding: 0,
            limits: SeedLimits::default(),
            file_count: 1,
        }
    }

    fn radarr_fields() -> Vec<String> {
        [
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
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn version_satisfies_radarr_without_labels() {
        let v = version_string();
        assert!(
            v.starts_with("3.00 "),
            "Radarr needs >= 2.40 and < 4.0 first: {v}"
        );
    }

    #[test]
    fn ids_parse_every_form() {
        assert_eq!(Ids::parse(&json!({})).unwrap(), Ids::All);
        assert_eq!(
            Ids::parse(&json!({"ids": "recently-active"})).unwrap(),
            Ids::All
        );
        let hash = Id20::from_str(HASH).unwrap();
        assert_eq!(
            Ids::parse(&json!({"ids": [HASH, 4]})).unwrap(),
            Ids::Some(vec![Selector::Hash(hash), Selector::Id(4)])
        );
        assert_eq!(
            Ids::parse(&json!({"ids": [HASH.to_uppercase()]})).unwrap(),
            Ids::Some(vec![Selector::Hash(hash)]),
            "Radarr sends hashes upper-cased"
        );
        assert_eq!(
            Ids::parse(&json!({"ids": 7})).unwrap(),
            Ids::Some(vec![Selector::Id(7)])
        );
        assert!(Ids::parse(&json!({"ids": ["nothex"]})).is_err());
        assert!(Ids::parse(&json!({"ids": [true]})).is_err());

        let ids = Ids::parse(&json!({"ids": [HASH]})).unwrap();
        assert!(ids.matches(None, &hash));
        assert!(!ids.matches(Some(1), &Id20::default()));
    }

    #[test]
    fn fields_answer_radarrs_torrent_get() {
        let f = view(Status::Downloading, 400).fields(&radarr_fields());
        assert_eq!(f["hashString"], HASH);
        assert_eq!(f["downloadDir"], "/data/radarr");
        assert_eq!(f["status"], 4);
        assert_eq!(f["eta"], 4, "400 bytes left at 100 B/s");
        assert_eq!(f["isFinished"], false);
        assert_eq!(f["file-count"], 1);
        assert_eq!(f["fileCount"], 1);
        assert_eq!(f["labels"], json!([]));
        assert_eq!(f["errorString"], "");
        assert!(
            !view(Status::Downloading, 0)
                .fields(&["nope".into()])
                .contains_key("nope")
        );
    }

    #[test]
    fn stopped_and_complete_is_finished() {
        let f = view(Status::Stopped, 0).fields(&radarr_fields());
        assert_eq!(f["isFinished"], true);
        assert_eq!(f["eta"], -1);
        let seeding = view(Status::Seeding, 0).fields(&radarr_fields());
        assert_eq!(seeding["isFinished"], false);
    }

    #[test]
    fn resolving_magnet_has_no_id() {
        let mut v = view(Status::Downloading, 0);
        v.id = None;
        v.total_size = 0;
        let f = v.fields(&radarr_fields());
        assert!(!f.contains_key("id"));
        assert_eq!(f["totalSize"], 0, "Radarr shows a size-0 torrent as queued");
    }

    #[test]
    fn seed_limits_follow_transmission_modes() {
        let mut l = SeedLimits::default();
        // Global mode follows the session: share off stops at ratio 0.
        assert!(l.reached(Some(0.0), 0.0, 0));
        assert!(!l.reached(None, 5.0, 99_999));
        l.apply(&json!({"seedRatioLimit": 1.0, "seedRatioMode": 1}))
            .unwrap();
        assert!(
            !l.reached(Some(0.0), 0.5, 0),
            "the torrent's own ratio wins"
        );
        assert!(l.reached(Some(0.0), 1.0, 0));
        l.apply(&json!({"seedIdleLimit": 60, "seedIdleMode": 1}))
            .unwrap();
        assert!(l.reached(None, 0.0, 3601), "seed time passed");
        assert!(!l.reached(None, 0.0, 3600), "Radarr needs strictly more");
        l.apply(&json!({"seedRatioMode": 2, "seedIdleMode": 2}))
            .unwrap();
        let mut time_only = SeedLimits::default();
        time_only
            .apply(&json!({"seedIdleLimit": 60, "seedIdleMode": 1}))
            .unwrap();
        assert!(
            !time_only.reached(Some(0.0), 0.0, 10),
            "a required seed time outlasts share off"
        );
        assert!(time_only.reached(Some(0.0), 0.0, 3605));
        assert!(
            !l.reached(Some(0.0), 9.0, 99_999),
            "unlimited seeds forever"
        );
        assert!(l.apply(&json!({"seedRatioMode": 7})).is_err());
    }
}

//! Gain tables sampled ahead of time and kept in a file
//! (`docs/from-file-evaluator-architecture.md`).
//!
//! A precomputed evaluation samples one gain table per crossover band when
//! the renderer starts: a pure function of the settings it is built with.
//! `orender generate-vbap` writes those tables to a file; a renderer given the
//! file takes a table from it instead of sampling the same one again.
//!
//! The file belongs to the evaluation layer: no backend knows about it, and
//! it holds no backend state. Each table is stored under the settings it was
//! sampled with ([`TableSettings`]) and is only ever handed out for the same
//! ones, so a renderer with a file plays what it would play without.
//!
//! # Layout of the file
//!
//! Little-endian. `OEVL`, the format version (`u32`), the CRC-32 of all that
//! follows (`u32`), the length of the header (`u32`), the header (JSON: the
//! settings and the size of each table), then the gains of each table in the
//! header's order: one zlib stream per table, its size steps one after the
//! other as `f32`.
//!
//! A file is untrusted input. Everything it declares is checked against the
//! bytes there are before anything is allocated for it, and a table is only
//! inflated into the size the renderer itself computed for it.

use file_config::{FileConfig, TableKeys};
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Display;
use std::io::{Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, Crc, read::ZlibDecoder, write::ZlibEncoder};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::backend_registry::TopologyBuildPlan;
use crate::config::RenderConfig;
use crate::render_backend::PreparedRenderEngine;

pub mod file_config;
mod settings;

pub use settings::NoSettings;

const MAGIC: &[u8; 4] = b"OEVL";
/// Version 1 is the single-band artifact of `render_backend::evaluation_artifact`,
/// which this reader refuses: it does not say which band it is of.
const VERSION: u32 = 2;
/// The magic, the version, the checksum and the header's length.
const PREAMBLE_BYTES: usize = 16;
/// Largest file read. The bands of a 9.1.6 layout on the finer of the default
/// grids, with four object-size intervals, make one of 40 MB.
pub const MAX_FILE_BYTES: usize = 256 << 20;
/// Largest header read. A 24-speaker layout's settings take a few kilobytes
/// per band.
const MAX_HEADER_BYTES: usize = 4 << 20;
/// Most tables in a file, far above the bands a layout can have: a lookup
/// goes through all of them.
const MAX_TABLES: usize = 256;

/// The revision of what the built-in gain models compute. Raise it with any
/// change that alters a gain for unchanged settings (`pinned_gains` fails
/// then): a file written before the change is refused as stale instead of
/// playing the old gains.
pub const GAIN_MODEL_REVISION: u32 = 1;

/// How far apart two coordinates, within -1 to 1, that a layout's angles were
/// converted into may be and still be the same: the conversion goes through
/// the platform's trigonometry, whose last bit is not the same everywhere.
/// Far below what a layout is ever edited by.
const COORDINATE_TOLERANCE: f32 = 2e-6;

/// Everything a gain table was sampled with, one line per setting, in the
/// order they were added. Numbers are written in their shortest form that
/// reads back to the same bits, so two tables have equal lines exactly when
/// they were sampled with equal settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableSettings {
    lines: Vec<Line>,
}

#[derive(Clone, Debug, PartialEq)]
struct Line {
    name: String,
    value: String,
    /// `value` is coordinates, compared within [`COORDINATE_TOLERANCE`].
    coordinates: bool,
}

/// One setting on which the table asked for and a stored one differ. `None`:
/// that side does not have the setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub name: String,
    pub wanted: Option<String>,
    pub stored: Option<String>,
}

impl Display for Difference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side = |value: &Option<String>| value.as_deref().map_or("absent".into(), shown);
        write!(
            f,
            "{} is {} here and {} in the file",
            shown(&self.name),
            side(&self.wanted),
            side(&self.stored)
        )
    }
}

/// A text of the file as a message shows it: a file can hold anything.
fn shown(text: &str) -> String {
    const LONGEST: usize = 80;
    let printable = |c: char| if c.is_control() { '?' } else { c };
    let mut shown: String = text.chars().take(LONGEST).map(printable).collect();
    if text.chars().nth(LONGEST).is_some() {
        shown.push_str("...");
    }
    shown
}

impl TableSettings {
    /// Add a setting. Each has a name of its own.
    pub fn push(&mut self, name: impl Into<String>, value: impl Display) {
        self.lines.push(Line {
            name: name.into(),
            value: value.to_string(),
            coordinates: false,
        });
    }

    /// Add coordinates, within -1 to 1, which a layout's angles may have been
    /// converted into: they can differ in the last bit from one platform to
    /// another.
    pub fn push_coordinates(&mut self, name: impl Into<String>, values: &[f32]) {
        self.lines.push(Line {
            name: name.into(),
            value: join(values),
            coordinates: true,
        });
    }

    /// The settings on which `stored` differs from these, in order; empty
    /// when a table stored under it is the one these settings sample.
    fn differences(&self, stored: &[(String, String)]) -> Vec<Difference> {
        let mut differences = Vec::new();
        self.compare(stored, |name, wanted, stored| {
            differences.push(Difference {
                name: name.to_string(),
                wanted: wanted.map(str::to_string),
                stored: stored.map(str::to_string),
            });
        });
        differences
    }

    /// Call `differs` with the name of each setting on which `stored` differs
    /// from these, and its value on both sides.
    fn compare(
        &self,
        stored: &[(String, String)],
        mut differs: impl FnMut(&str, Option<&str>, Option<&str>),
    ) {
        for (at, line) in self.lines.iter().enumerate() {
            // Both sides are written in the same order: look there first.
            let found = stored
                .get(at)
                .filter(|(name, _)| *name == line.name)
                .or_else(|| stored.iter().find(|(name, _)| *name == line.name))
                .map(|(_, value)| value.as_str());
            if found.is_none_or(|value| !line.accepts(value)) {
                differs(&line.name, Some(&line.value), found);
            }
        }
        for (at, (name, value)) in stored.iter().enumerate() {
            let known = self.lines.get(at).is_some_and(|line| line.name == *name)
                || self.lines.iter().any(|line| line.name == *name);
            if !known {
                differs(name, None, Some(value));
            }
        }
    }

    fn to_stored(&self) -> Vec<(String, String)> {
        self.lines
            .iter()
            .map(|line| (line.name.clone(), line.value.clone()))
            .collect()
    }
}

impl Line {
    fn accepts(&self, stored: &str) -> bool {
        if self.value == stored {
            return true;
        }
        self.coordinates
            && match (parse(&self.value), parse(stored)) {
                (Some(wanted), Some(stored)) => {
                    wanted.len() == stored.len()
                        && wanted
                            .iter()
                            .zip(&stored)
                            .all(|(a, b)| (a - b).abs() <= COORDINATE_TOLERANCE)
                }
                _ => false,
            }
    }
}

/// Whether two settings have one name: only one of them would be compared.
fn repeated(settings: &[(String, String)]) -> bool {
    let mut names = HashSet::with_capacity(settings.len());
    !settings.iter().all(|(name, _)| names.insert(name))
}

/// Numbers as a setting's value: each in its shortest exact form.
pub fn join(values: &[f32]) -> String {
    let values: Vec<String> = values.iter().map(f32::to_string).collect();
    values.join(" ")
}

fn parse(value: &str) -> Option<Vec<f32>> {
    value.split(' ').map(|v| v.parse().ok()).collect()
}

/// A key this build does not know is ignored, so that the version stays the
/// same when a section is added that changes nothing in the tables.
#[derive(Serialize, Deserialize)]
struct Header {
    /// The version of Omniphony that wrote the file, for the messages.
    generator: String,
    gain_model_revision: u32,
    /// The config the tables are for ([`file_config`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config: Option<serde_json::Value>,
    tables: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    settings: Vec<(String, String)>,
    /// Size steps: 1, or one per object-size step.
    steps: usize,
    /// Gains in each step.
    gains: usize,
    /// Compressed length.
    bytes: usize,
}

/// The tables of a file, or those a file is being made of. They are kept
/// compressed: a table is inflated when a band asks for it, off the render
/// thread like any band build.
#[derive(Default)]
pub struct GainTables {
    tables: Vec<StoredTable>,
    config: Option<serde_json::Value>,
    /// What [`StoredTable::payload`] points into.
    bytes: Vec<u8>,
}

struct StoredTable {
    settings: Vec<(String, String)>,
    steps: usize,
    gains: usize,
    payload: Range<usize>,
}

/// What a set of tables has for the settings asked.
#[derive(Debug, PartialEq)]
pub enum Lookup {
    /// The gains, one vector per size step.
    Found(Vec<Vec<f32>>),
    /// No table was sampled with these settings. Where the closest one
    /// differs; empty when there is no table at all.
    Differs(Vec<Difference>),
}

impl GainTables {
    /// Read the file at `path`, refusing one that is not a gain table file of
    /// this version, is damaged, or was sampled by other gain models.
    pub fn read(path: &Path) -> Result<Self> {
        crate::bounded_read::read(path, MAX_FILE_BYTES as u64)
            .map_err(anyhow::Error::from)
            .and_then(Self::from_bytes)
            .with_context(|| format!("gain table file '{}'", path.display()))
    }

    pub fn from_bytes(mut bytes: Vec<u8>) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_FILE_BYTES,
            "larger than the {} MiB a gain table file may be",
            MAX_FILE_BYTES >> 20
        );
        ensure!(
            bytes.starts_with(MAGIC),
            "not a gain table file; make one with `orender generate-vbap`"
        );
        let version = word(&bytes, 4)?;
        ensure!(
            version == VERSION,
            "format version {version}, this build reads version {VERSION}; \
             make the file again with this build's `orender generate-vbap`"
        );
        let checksum = word(&bytes, 8)?;
        ensure!(
            crc(&bytes[12..]) == checksum,
            "the file is truncated or damaged (its checksum does not match)"
        );
        let header_len = word(&bytes, 12)? as usize;
        ensure!(header_len <= MAX_HEADER_BYTES, "the header is too long");
        let payload_start = PREAMBLE_BYTES + header_len;
        let header = bytes
            .get(PREAMBLE_BYTES..payload_start)
            .context("the header runs past the end of the file")?;
        let header: Header = serde_json::from_slice(header).context("unreadable header")?;
        ensure!(
            header.gain_model_revision == GAIN_MODEL_REVISION,
            "made by Omniphony {}, whose gain models are not this build's (revision {}, here \
             {GAIN_MODEL_REVISION}); make the file again with this build's `orender generate-vbap`",
            shown(&header.generator),
            header.gain_model_revision
        );
        ensure!(header.tables.len() <= MAX_TABLES, "too many tables");
        let mut start = payload_start;
        let mut tables = Vec::with_capacity(header.tables.len());
        for entry in header.tables {
            ensure!(
                !repeated(&entry.settings),
                "a table has two settings of one name"
            );
            let end = start
                .checked_add(entry.bytes)
                .filter(|end| *end <= bytes.len())
                .context("a table runs past the end of the file")?;
            tables.push(StoredTable {
                settings: entry.settings,
                steps: entry.steps,
                gains: entry.gains,
                payload: start..end,
            });
            start = end;
        }
        ensure!(start == bytes.len(), "bytes after the last table");
        bytes.shrink_to_fit();
        Ok(Self {
            tables,
            config: header.config,
            bytes,
        })
    }

    /// Add a table: its gains, one slice per size step, all of one length, and
    /// all of them numbers. A table already there under the same settings is
    /// kept.
    pub fn add(&mut self, settings: &TableSettings, steps: &[&[f32]]) -> Result<()> {
        let stored = settings.to_stored();
        ensure!(!repeated(&stored), "two settings of one name");
        let gains = steps.first().map_or(0, |step| step.len());
        if gains == 0 || steps.iter().any(|step| step.len() != gains) {
            bail!("a gain table needs gains, as many in each size step");
        }
        ensure!(
            steps.iter().copied().flatten().all(|gain| gain.is_finite()),
            "the table holds a gain that is no number"
        );
        if let Some((table, differences)) = self.closest(settings)
            && differences.is_empty()
        {
            ensure!(
                table.steps == steps.len() && table.gains == gains,
                "two tables of different sizes have the same settings"
            );
            return Ok(());
        }
        let start = self.bytes.len();
        let mut encoder = ZlibEncoder::new(&mut self.bytes, Compression::new(6));
        for gain in steps.iter().copied().flatten() {
            encoder.write_all(&gain.to_le_bytes())?;
        }
        encoder.finish()?;
        self.tables.push(StoredTable {
            settings: stored,
            steps: steps.len(),
            gains,
            payload: start..self.bytes.len(),
        });
        Ok(())
    }

    /// Have the file carry the rendering settings of `render`, a config as a
    /// Save writes it ([`file_config`]).
    pub fn set_config(&mut self, render: &RenderConfig) -> Result<()> {
        self.config = Some(file_config::to_value(render)?);
        Ok(())
    }

    /// See [`TableFile::config_over`].
    fn config_over(
        &self,
        path: &Path,
        render: &mut RenderConfig,
        flags: &TableKeys,
    ) -> Result<FileConfig> {
        self.config
            .as_ref()
            .context("it carries no config; make it again with `orender generate-vbap`")
            .and_then(|section| FileConfig::over(section, path, render, flags))
            .with_context(|| format!("gain table file '{}'", path.display()))
    }

    /// The file these tables make.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let header = serde_json::to_vec(&Header {
            generator: env!("CARGO_PKG_VERSION").to_string(),
            gain_model_revision: GAIN_MODEL_REVISION,
            config: self.config.clone(),
            tables: self
                .tables
                .iter()
                .map(|table| Entry {
                    settings: table.settings.clone(),
                    steps: table.steps,
                    gains: table.gains,
                    bytes: table.payload.len(),
                })
                .collect(),
        })?;
        ensure!(
            header.len() <= MAX_HEADER_BYTES && self.tables.len() <= MAX_TABLES,
            "too many tables or settings for one file"
        );
        let mut body = Vec::with_capacity(4 + header.len() + self.bytes.len());
        body.extend_from_slice(&u32::try_from(header.len())?.to_le_bytes());
        body.extend_from_slice(&header);
        for table in &self.tables {
            body.extend_from_slice(&self.bytes[table.payload.clone()]);
        }
        let mut file = Vec::with_capacity(12 + body.len());
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&VERSION.to_le_bytes());
        file.extend_from_slice(&crc(&body).to_le_bytes());
        file.extend_from_slice(&body);
        ensure!(
            file.len() <= MAX_FILE_BYTES,
            "the tables make a file over the {} MiB one may be",
            MAX_FILE_BYTES >> 20
        );
        Ok(file)
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The table sampled with `settings`, which the caller knows to be
    /// `steps` size steps of `gains` gains: the memory it takes is the
    /// caller's to bound, never what the file says. An error is a table whose
    /// contents are not that.
    pub fn lookup(&self, settings: &TableSettings, steps: usize, gains: usize) -> Result<Lookup> {
        let Some((table, differences)) = self.closest(settings) else {
            return Ok(Lookup::Differs(Vec::new()));
        };
        if !differences.is_empty() {
            return Ok(Lookup::Differs(differences));
        }
        ensure!(
            table.steps == steps && table.gains == gains,
            "the table has {} x {} gains where these settings sample {steps} x {gains}",
            table.steps,
            table.gains
        );
        let payload = &self.bytes[table.payload.clone()];
        let mut decoder = ZlibDecoder::new(payload);
        let mut read = Vec::with_capacity(steps);
        for _ in 0..steps {
            read.push(read_gains(&mut decoder, gains)?);
        }
        // Reaching the end is what verifies the stream's own checksum.
        ensure!(
            decoder.read(&mut [0u8]).context("damaged table")? == 0,
            "the table holds more gains than it says"
        );
        ensure!(
            decoder.total_in() == payload.len() as u64,
            "damaged table: bytes after its gains"
        );
        Ok(Lookup::Found(read))
    }

    /// The table stored under the settings nearest to `settings`.
    fn closest(&self, settings: &TableSettings) -> Option<(&StoredTable, Vec<Difference>)> {
        let distance = |table: &&StoredTable| {
            let mut distance = 0usize;
            settings.compare(&table.settings, |_, _, _| distance += 1);
            distance
        };
        let table = self.tables.iter().min_by_key(distance)?;
        Some((table, settings.differences(&table.settings)))
    }
}

/// Keeps the tables a renderer samples, for a file. Set on its control
/// ([`crate::live_params::RendererControl::set_table_recorder`]), every band
/// built from then on puts its table there.
#[derive(Default)]
pub struct TableRecorder(Mutex<GainTables>);

impl TableRecorder {
    /// Take the tables `plan` sampled into `engine`. An error when they could
    /// not be told apart in a file, which fails the band's build with it.
    pub(crate) fn record(
        &self,
        plan: &TopologyBuildPlan,
        engine: &PreparedRenderEngine,
    ) -> Result<()> {
        let settings = settings::of_plan(plan)
            .map_err(|why| anyhow::anyhow!("no gain table can be kept in a file: {why}"))?;
        self.0.lock().add(&settings, &engine.sampled_tables())
    }

    /// The tables recorded so far, which leave the recorder.
    pub fn finish(&self) -> Result<GainTables> {
        let tables = std::mem::take(&mut *self.0.lock());
        ensure!(
            !tables.is_empty(),
            "no gain table was sampled: the layout has no speaker to place an object on"
        );
        Ok(tables)
    }
}

/// A gain table file read before there is a renderer to take its tables, to
/// check it or for the config it carries: a file can be large, and is read once
/// per start. The first renderer built from the section it is in, or from a copy
/// of that section, takes it out ([`TableFile::of`]); no copy holds it longer.
#[derive(Clone)]
pub struct ReadAhead(Arc<Mutex<Option<TableFile>>>);

impl ReadAhead {
    pub fn new(file: TableFile) -> Self {
        Self(Arc::new(Mutex::new(Some(file))))
    }
}

impl std::fmt::Debug for ReadAhead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReadAhead")
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many gain table files `run` reads on this thread.
#[cfg(any(test, feature = "test-support"))]
pub fn files_read_by(run: impl FnOnce()) -> usize {
    let before = READS.get();
    run();
    READS.get() - before
}

/// A file a renderer takes its tables from, on its control
/// ([`crate::live_params::RendererControl::set_table_file`]).
pub struct TableFile {
    path: PathBuf,
    tables: GainTables,
    /// What was last said of each band: why it is not on the file, or nothing
    /// when it is.
    said: Mutex<HashMap<String, String>>,
}

impl TableFile {
    /// The file `render` names (`vbap_table`), if it names one: the one read
    /// ahead for that section, or else read now.
    pub fn of(render: &RenderConfig) -> Option<Result<Self>> {
        let path = render.vbap_table.as_deref()?;
        let ahead = render.table_read_ahead.as_ref();
        let ahead = ahead.and_then(|ahead| ahead.0.lock().take());
        Some(match ahead.filter(|file| file.path == path) {
            Some(file) => Ok(file),
            None => Self::read(path),
        })
    }

    /// Put the rendering settings the file carries over those of `render`,
    /// but for what was changed on the device since. `flags` is what the
    /// command line asked for.
    pub fn config_over(&self, render: &mut RenderConfig, flags: &TableKeys) -> Result<FileConfig> {
        self.tables.config_over(&self.path, render, flags)
    }

    /// Read the file at `path` ([`GainTables::read`]).
    pub fn read(path: &Path) -> Result<Self> {
        #[cfg(any(test, feature = "test-support"))]
        READS.with(|reads| reads.set(reads.get() + 1));
        Ok(Self {
            path: path.to_path_buf(),
            tables: GainTables::read(path)?,
            said: Mutex::default(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The tables `plan` would sample, `steps` of `gains` gains, if the file
    /// holds them. If not they are to be computed.
    pub(crate) fn tables_for(
        &self,
        plan: &TopologyBuildPlan,
        steps: usize,
        gains: usize,
    ) -> Option<Vec<Vec<f32>>> {
        // `news`: what tells this reason from another. The values are left
        // out, which change at every step of a speaker being moved.
        let (news, why) = match settings::of_plan(plan) {
            Err(why) => (why.to_string(), why.to_string()),
            Ok(settings) => match self.tables.lookup(&settings, steps, gains) {
                Ok(Lookup::Found(tables)) => {
                    self.say(plan, log::Level::Info, "", "taken from the file");
                    return Some(tables);
                }
                Ok(Lookup::Differs(differences)) => {
                    let names = differences.iter().map(|d| d.name.as_str());
                    (names.collect::<Vec<_>>().join(", "), mismatch(&differences))
                }
                Err(error) => (format!("{error:#}"), format!("{error:#}")),
            },
        };
        let why = format!("computed, as the file has none for it: {why}");
        self.say(plan, log::Level::Warn, &news, &why);
        None
    }

    /// Say why the band of `plan` is not on the file, which is not asked:
    /// it has no table, or keeps a gain model built before `plan` was made.
    pub(crate) fn not_asked(&self, plan: &TopologyBuildPlan, why: &str) {
        self.say(plan, log::Level::Info, why, why);
    }

    /// Log what becomes of the table of the band of `plan` when `news` is not
    /// what it last was: a speaker being moved asks for every band many times
    /// a second.
    fn say(&self, plan: &TopologyBuildPlan, level: log::Level, news: &str, what: &str) {
        let names = plan.layout.speakers.iter().map(|s| s.name.as_str());
        let band = names.collect::<Vec<_>>().join(" ");
        let level = match self.is_news(&band, news) {
            true => level,
            false => log::Level::Debug,
        };
        let path = self.path.display();
        log::log!(level, "{path}: gain table of the band of {band}: {what}");
    }

    fn is_news(&self, band: &str, news: &str) -> bool {
        let before = self.said.lock().insert(band.into(), news.into());
        before.as_deref() != Some(news)
    }
}

/// The first few differences, which tell a changed room from another layout.
fn mismatch(differences: &[Difference]) -> String {
    const SHOWN: usize = 3;
    if differences.is_empty() {
        return "the file is empty".to_string();
    }
    let shown: Vec<String> = differences
        .iter()
        .take(SHOWN)
        .map(Difference::to_string)
        .collect();
    let more = differences.len().saturating_sub(SHOWN);
    match more {
        0 => shown.join("; "),
        _ => format!("{}; and {more} more", shown.join("; ")),
    }
}

fn read_gains(from: &mut impl Read, count: usize) -> Result<Vec<f32>> {
    let mut gains = Vec::with_capacity(count);
    let mut buffer = [0u8; 4096];
    while gains.len() < count {
        let wanted = (count - gains.len()).saturating_mul(4).min(buffer.len());
        let chunk = &mut buffer[..wanted];
        from.read_exact(chunk).context("damaged table")?;
        for gain in chunk.as_chunks::<4>().0 {
            let gain = f32::from_le_bytes(*gain);
            ensure!(gain.is_finite(), "the table holds a gain that is no number");
            gains.push(gain);
        }
    }
    Ok(gains)
}

fn word(bytes: &[u8], at: usize) -> Result<u32> {
    bytes
        .get(at..)
        .and_then(|rest| rest.first_chunk::<4>())
        .map(|word| u32::from_le_bytes(*word))
        .context("the file is truncated")
}

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(bytes);
    crc.sum()
}

#[cfg(test)]
mod file_tests;
// The gains of the native panner.
#[cfg(all(test, not(feature = "saf_vbap")))]
mod pinned_gains;
#[cfg(test)]
mod tests;

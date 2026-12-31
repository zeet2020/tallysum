//! Hash a folder tree or a single file, save the result as a checksum file, compare against one.
//!
//! Files are written in the tagged format (`BLAKE3 (path) = hex`), which `sha256sum -c`
//! and `b3sum -c` accept. Plain `hex  path` files made by those tools can be read too.

use rayon::prelude::*;
use serde::{Deserialize, Serialize, Serializer};
use sha2::Digest;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}, Mutex},
    time::Instant,
};

type Hash = [u8; 32];

/// From this size on, BLAKE3 hashes one file at a time using every core.
const BIG: u64 = 64 << 20;

/// A checksum file is read into memory. Enough for about 7 million files with long paths,
/// while a video picked by mistake is refused before it fills the memory.
const MAX_MANIFEST: u64 = 1 << 30;

/// Lines of each list sent to the UI, which cannot draw millions. Saved files are never cut.
const PREVIEW: usize = 2000;

#[derive(Serialize)]
struct Preview<'a, T> {
    total: usize,
    lines: &'a [T],
}

fn preview<T: Serialize, S: Serializer>(lines: &[T], s: S) -> Result<S::Ok, S::Error> {
    Preview { total: lines.len(), lines: &lines[..lines.len().min(PREVIEW)] }.serialize(s)
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Algo {
    Blake3,
    Sha256,
}

impl Algo {
    fn tag(self) -> &'static str {
        match self {
            Algo::Blake3 => "BLAKE3",
            Algo::Sha256 => "SHA256",
        }
    }
}

/// Progress counters and cancel flag of one run, shared with the UI.
#[derive(Default)]
pub struct Job {
    cancel: AtomicBool,
    files: AtomicU64,
    files_total: AtomicU64,
    bytes: AtomicU64,
    bytes_total: AtomicU64,
    /// Files being read right now, to name the one a disk is stuck on.
    reading: Mutex<BTreeSet<String>>,
}

impl Job {
    pub fn cancel(&self) {
        self.cancel.store(true, Relaxed);
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Relaxed)
    }
    pub fn reading(&self) -> Vec<String> {
        self.reading.lock().unwrap().iter().cloned().collect()
    }
    fn stop_if_cancelled(&self) -> Result<(), String> {
        if self.cancelled() { Err("Cancelled".into()) } else { Ok(()) }
    }
    pub fn snapshot(&self) -> [u64; 4] {
        [&self.files, &self.files_total, &self.bytes, &self.bytes_total].map(|n| n.load(Relaxed))
    }
}

/// (path, reason) for everything that could not be read. The picked folder itself is `.`.
type Errors = Vec<(String, String)>;

/// Checksums from one run, kept until the user saves them.
pub struct Hashes {
    root: PathBuf,
    single: bool,
    algo: Algo,
    entries: Vec<(String, Hash)>,
}

/// What the UI shows about a run.
#[derive(Debug, Serialize)]
pub struct Hashed {
    algo: &'static str,
    files: usize,
    preview: Vec<String>,
    bytes: u64,
    #[serde(serialize_with = "preview")]
    errors: Errors,
    skipped: usize,
    secs: f64,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    algo: String,
    ok: usize,
    /// `hex  path` of each file that is fine.
    #[serde(serialize_with = "preview")]
    matched: Vec<String>,
    #[serde(serialize_with = "preview")]
    changed: Vec<String>,
    #[serde(serialize_with = "preview")]
    missing: Vec<String>,
    #[serde(serialize_with = "preview")]
    new: Vec<String>,
    /// (old path, new path)
    #[serde(serialize_with = "preview")]
    moved: Vec<(String, String)>,
    #[serde(serialize_with = "preview")]
    errors: Errors,
    skipped: usize,
    bytes: u64,
    secs: f64,
}

// ---------- scanning ----------

struct Entry {
    path: String,
    size: u64,
}

#[derive(Default)]
struct Scan {
    files: Vec<Entry>,
    /// Symlinks and special files: never followed or read, only counted.
    skipped: HashSet<String>,
    errors: Errors,
}

/// Path relative to `root` with `/` separators. None if the name is not valid Unicode.
fn relative(root: &Path, path: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = path.strip_prefix(root).ok()?.components().map(|c| c.as_os_str().to_str()).collect();
    Some(parts?.join("/"))
}

/// walkdir's own text is only "i/o error for operation", without the cause.
fn reason(e: &walkdir::Error) -> String {
    e.io_error().map_or_else(|| e.to_string(), |io| io.to_string())
}

/// `root` and `exclude` must be canonical. `exclude` is the checksum file itself.
fn scan(root: &Path, exclude: Option<&Path>, job: &Job) -> Result<Scan, String> {
    let start = Instant::now();
    let mut s = Scan::default();
    for item in walkdir::WalkDir::new(root) {
        job.stop_if_cancelled()?;
        let entry = match item {
            Ok(e) => e,
            Err(e) => {
                let p = e.path().unwrap_or(root);
                let name = if p == root { ".".into() } else { relative(root, p).unwrap_or_else(|| p.to_string_lossy().into_owned()) };
                s.errors.push((name, reason(&e)));
                continue;
            }
        };
        let path = entry.path();
        if entry.file_type().is_dir() || Some(path) == exclude {
            continue;
        }
        // Reported instead of silently ignored: such names cannot be stored portably.
        let Some(rel) = relative(root, path) else {
            s.errors.push((path.to_string_lossy().into_owned(), "file name is not valid Unicode".into()));
            continue;
        };
        if !entry.file_type().is_file() {
            s.skipped.insert(rel);
            continue;
        }
        match entry.metadata() {
            Ok(m) => s.files.push(Entry { path: rel, size: m.len() }),
            Err(e) => s.errors.push((rel, reason(&e))),
        }
    }
    s.files.sort_by(|a, b| a.path.cmp(&b.path));
    for (path, e) in &s.errors {
        log::warn!("cannot read {path:?}: {e}");
    }
    log::debug!("listed {root:?} in {:?}: {} files, {} links or special files, {} unreadable", start.elapsed(), s.files.len(), s.skipped.len(), s.errors.len());
    Ok(s)
}

/// What the user picked: a folder, or a single file as its folder plus itself.
/// A picked link to a file is followed, but keeps its own name.
fn resolve(target: &Path) -> Result<(PathBuf, Option<Entry>), String> {
    let fail = |e: io::Error| format!("{}: {e}", target.display());
    let meta = fs::metadata(target).map_err(fail)?;
    if meta.is_dir() {
        return Ok((target.canonicalize().map_err(fail)?, None));
    }
    let full = std::path::absolute(target).map_err(fail)?;
    match (meta.is_file(), full.parent(), full.file_name()) {
        (true, Some(parent), Some(name)) => {
            let path = name.to_str().ok_or("File name is not valid Unicode")?.to_string();
            Ok((parent.canonicalize().map_err(fail)?, Some(Entry { path, size: meta.len() })))
        }
        _ => Err(format!("{} is not a regular file or folder", target.display())),
    }
}

// ---------- hashing ----------

enum Hasher {
    Blake3(Box<blake3::Hasher>),
    Sha256(sha2::Sha256),
}

// Plain reads, not mmap: with mmap a failing disk or a file truncated mid-read kills
// the whole process with SIGBUS, where a read returns an error we can report.
fn hash_file(path: &Path, size: u64, algo: Algo, job: &Job) -> io::Result<Hash> {
    let split = algo == Algo::Blake3 && size >= BIG;
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; if split { 16 << 20 } else { size.saturating_add(1).clamp(4 << 10, 256 << 10) as usize }];
    let mut hasher = match algo {
        Algo::Blake3 => Hasher::Blake3(Box::new(blake3::Hasher::new())),
        Algo::Sha256 => Hasher::Sha256(sha2::Sha256::new()),
    };
    loop {
        if job.cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        match &mut hasher {
            Hasher::Blake3(h) if split => drop(h.update_rayon(&buf[..n])),
            Hasher::Blake3(h) => drop(h.update(&buf[..n])),
            Hasher::Sha256(h) => h.update(&buf[..n]),
        }
        job.bytes.fetch_add(n as u64, Relaxed);
    }
    Ok(match hasher {
        Hasher::Blake3(h) => *h.finalize().as_bytes(),
        Hasher::Sha256(h) => h.finalize().into(),
    })
}

/// `threads` 0 = one per core. 1 suits spinning disks, where parallel reads cause seeking.
fn hash_all<'a>(root: &Path, files: &[&'a Entry], algo: Algo, threads: usize, job: &Job) -> Result<HashMap<&'a str, io::Result<Hash>>, String> {
    job.files_total.store(files.len() as u64, Relaxed);
    job.bytes_total.store(files.iter().map(|f| f.size).sum(), Relaxed);
    let start = Instant::now();
    let one = |f: &&'a Entry| {
        // After a cancel every file still waiting comes through here. Those are not worth a line.
        if !job.cancelled() {
            log::trace!("reading {:?}, {} bytes", f.path, f.size);
        }
        job.reading.lock().unwrap().insert(f.path.clone());
        let hash = hash_file(&root.join(&f.path), f.size, algo, job);
        job.reading.lock().unwrap().remove(&f.path);
        match &hash {
            Err(e) if !job.cancelled() => log::warn!("cannot read {:?}: {e}", f.path),
            _ => {}
        }
        job.files.fetch_add(1, Relaxed);
        (f.path.as_str(), hash)
    };
    let (big, small): (Vec<&Entry>, Vec<&Entry>) = files.iter().partition(|f| algo == Algo::Blake3 && f.size >= BIG);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(|e| e.to_string())?;
    log::debug!("hashing {} small and {} big files, {} bytes, on {} threads", small.len(), big.len(), job.bytes_total.load(Relaxed), pool.current_num_threads());
    let done = pool.install(|| {
        let mut done: HashMap<_, _> = small.par_iter().with_max_len(1).map(one).collect();
        done.extend(big.iter().map(one));
        done
    });
    log::debug!("read {} bytes in {:?}", job.bytes.load(Relaxed), start.elapsed());
    job.stop_if_cancelled()?;
    Ok(done)
}

// ---------- checksum file format ----------

fn to_hex(h: &Hash) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

/// The way a checksum is shown on screen and in reports.
fn listing(path: &str, h: &Hash) -> String {
    format!("{}  {path}", to_hex(h))
}

fn from_hex(s: &str) -> Option<Hash> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r")
}

/// Same escaping as GNU coreutils: the line starts with `\` if the name needed it.
fn format_line(algo: Algo, path: &str, hash: &Hash) -> String {
    let escaped = escape(path);
    let mark = if escaped == path { "" } else { "\\" };
    format!("{mark}{} ({escaped}) = {}\n", algo.tag(), to_hex(hash))
}

fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        out.push(if c != '\\' { c } else {
            match chars.next()? {
                '\\' => '\\',
                'n' => '\n',
                'r' => '\r',
                _ => return None,
            }
        });
    }
    Some(out)
}

/// `untagged` is the algorithm assumed for plain `hex  path` lines, which do not name one.
fn parse_line(line: &str, untagged: Algo) -> Option<(Algo, String, Hash)> {
    let (escaped, line) = match line.strip_prefix('\\') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let tagged = [Algo::Blake3, Algo::Sha256].into_iter().find_map(|a| {
        let (path, hex) = line.strip_prefix(a.tag())?.strip_prefix(" (")?.rsplit_once(") = ")?;
        Some((a, path, from_hex(hex)?))
    });
    let (algo, path, hash) = match tagged {
        Some(t) => t,
        None => {
            let hash = from_hex(line.get(..64)?)?;
            let rest = &line[64..];
            (untagged, rest.strip_prefix("  ").or_else(|| rest.strip_prefix(" *"))?, hash)
        }
    };
    let path = if escaped { unescape(path)? } else { path.to_string() };
    let path = path.strip_prefix("./").unwrap_or(&path).to_string();
    (!path.is_empty()).then_some((algo, path, hash))
}

/// Any line that is not understood is an error: skipping it could hide a missing file.
fn parse(text: &str, untagged: Algo) -> Result<(Algo, BTreeMap<String, Hash>), String> {
    let mut algo = None;
    let mut entries = BTreeMap::new();
    // Some Windows editors put a byte order mark at the start.
    for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (a, path, hash) = parse_line(line, untagged)
            .ok_or_else(|| format!("Line {} is not a BLAKE3 or SHA-256 checksum line", i + 1))?;
        if *algo.get_or_insert(a) != a {
            return Err(format!("Line {}: file mixes BLAKE3 and SHA-256", i + 1));
        }
        if entries.insert(path.clone(), hash).is_some_and(|old| old != hash) {
            return Err(format!("Line {}: {path} is listed twice with different checksums", i + 1));
        }
    }
    Ok((algo.ok_or("No checksums in this file")?, entries))
}

// ---------- operations ----------

pub fn hash(target: &Path, algo: Algo, threads: usize, job: &Job) -> Result<(Hashed, Hashes), String> {
    let start = Instant::now();
    let (root, file) = resolve(target)?;
    let single = file.is_some();
    let mut scan = match file {
        Some(file) => Scan { files: vec![file], ..Default::default() },
        None => scan(&root, None, job)?,
    };
    let files: Vec<&Entry> = scan.files.iter().collect();
    let mut results = hash_all(&root, &files, algo, threads, job)?;
    let mut entries = Vec::with_capacity(files.len());
    for f in &files {
        match results.remove(f.path.as_str()) {
            Some(Ok(h)) => entries.push((f.path.clone(), h)),
            Some(Err(e)) => scan.errors.push((f.path.clone(), e.to_string())),
            None => unreachable!("every file gets a result"),
        }
    }
    if entries.is_empty() {
        return Err(match scan.errors.first() {
            Some((path, e)) if path == "." => format!("Could not read {}: {e}", target.display()),
            Some((path, e)) => format!("Could not read {path}: {e}"),
            None => "There are no files in this folder".into(),
        });
    }
    let info = Hashed {
        algo: algo.tag(),
        files: entries.len(),
        preview: entries.iter().take(PREVIEW).map(|(path, h)| listing(path, h)).collect(),
        bytes: job.bytes.load(Relaxed),
        errors: scan.errors,
        skipped: scan.skipped.len(),
        secs: start.elapsed().as_secs_f64(),
    };
    log::info!("generate: {} checksums, {} unreadable, {} skipped, {} bytes in {:.1} s", info.files, info.errors.len(), info.skipped, info.bytes, info.secs);
    Ok((info, Hashes { root, single, algo, entries }))
}

impl Hashes {
    pub fn write(&self, out: &Path) -> Result<(), String> {
        // When an older checksum file inside the folder is replaced, it must not list itself:
        // its old checksum would be wrong. Canonicalize fails if `out` is new, which is fine.
        let replaced = out.canonicalize().ok();
        let is_out = |path: &str| replaced.is_some() && self.root.join(path).canonicalize().ok() == replaced;
        if self.single && is_out(&self.entries[0].0) {
            return Err("This would overwrite the file itself, choose another name".into());
        }
        let inside = replaced.as_ref().and_then(|p| relative(&self.root, p));
        let text: String = self.entries.iter().filter(|(path, _)| Some(path) != inside.as_ref())
            .map(|(path, h)| format_line(self.algo, path, h)).collect();
        write_atomic(out, text.as_bytes())
    }
}

impl Report {
    pub fn summary(&self) -> String {
        format!(
            "{} matched, {} changed, {} missing, {} new, {} moved, {} unreadable",
            self.ok, self.changed.len(), self.missing.len(), self.new.len(), self.moved.len(), self.errors.len(),
        )
    }

    pub fn to_text(&self, target: &Path, manifest: &Path) -> String {
        let mut text = format!(
            "TallySum report\nChecked: {}\nAgainst: {} ({})\n\n{}\n\n",
            target.display(), manifest.display(), self.algo, self.summary(),
        );
        let mut add = |kind: &str, line: &str| text += &format!("{kind:<11}{}\n", escape(line));
        self.changed.iter().for_each(|p| add("CHANGED", p));
        self.missing.iter().for_each(|p| add("MISSING", p));
        self.new.iter().for_each(|p| add("NEW", p));
        self.moved.iter().for_each(|(old, new)| add("MOVED", &format!("{old} -> {new}")));
        self.errors.iter().for_each(|(p, e)| add("UNREADABLE", &format!("{p} ({e})")));
        self.matched.iter().for_each(|line| add("MATCHED", line));
        text
    }
}

/// An existing file is replaced only once the new one is complete.
pub fn write_atomic(out: &Path, data: &[u8]) -> Result<(), String> {
    let mut tmp = out.as_os_str().to_owned();
    tmp.push(format!(".partial-{}", std::process::id()));
    let fail = |e: io::Error| format!("Could not write {}: {e}", out.display());
    let created = File::options().write(true).create_new(true).open(&tmp);
    let result = created.and_then(|mut file| {
        let written = file.write_all(data).and_then(|_| file.sync_all()).and_then(|_| fs::rename(&tmp, out));
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written
    });
    match &result {
        Ok(()) => log::info!("saved {out:?}, {} bytes", data.len()),
        Err(e) => log::error!("could not write {out:?}: {e}"),
    }
    result.map_err(fail)
}

pub fn check(target: &Path, manifest: &Path, threads: usize, job: &Job) -> Result<Report, String> {
    let start = Instant::now();
    let (root, single) = resolve(target)?;
    let read_err = |e: io::Error| format!("Could not read {}: {e}", manifest.display());
    let manifest_path = manifest.canonicalize().map_err(read_err)?;
    let size = fs::metadata(&manifest_path).map_err(read_err)?.len();
    if size > MAX_MANIFEST {
        return Err(format!("{} is too big for a checksum file ({:.1} GB, the limit is 1 GB). Is it the right file?", manifest.display(), size as f64 / 1e9));
    }
    let text = fs::read_to_string(&manifest_path).map_err(read_err)?;
    let is_b3 = manifest.extension().is_some_and(|e| e.eq_ignore_ascii_case("b3") || e.eq_ignore_ascii_case("blake3"));
    let (algo, mut known) = parse(&text, if is_b3 { Algo::Blake3 } else { Algo::Sha256 })?;
    // Plain lines do not name their algorithm. A wrong guess makes every file look changed, so say it is one.
    let named = is_b3 || manifest.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains("sha256"))
        || text.lines().any(|l| l.trim_start_matches(['\u{feff}', '\\']).starts_with(algo.tag()));
    let label = if named { algo.tag().into() } else { format!("{} assumed (if it is BLAKE3, rename the checksum file to .b3)", algo.tag()) };
    log::debug!("checksum file has {} entries, {label}", known.len());
    if let Some(file) = single {
        let mut r = check_file(&root, &file, algo, &known, threads, job)?;
        r.algo = label;
        r.bytes = job.bytes.load(Relaxed);
        r.secs = start.elapsed().as_secs_f64();
        return Ok(r);
    }
    // `sha256sum * > sums` lists the still empty `sums` too. That entry can never match.
    if relative(&root, &manifest_path).is_some_and(|own| known.remove(&own).is_some()) && known.is_empty() {
        return Err("This checksum file lists only itself".into());
    }
    let scan = scan(&root, Some(&manifest_path), job)?;

    let mut r = Report { algo: label, skipped: scan.skipped.len(), errors: scan.errors, ..Default::default() };
    let present: HashSet<&str> = scan.files.iter().map(|f| f.path.as_str()).collect();
    let mut missing = Vec::new();
    for path in known.keys().filter(|p| !present.contains(p.as_str())) {
        // Not visible is not the same as gone: the folder above it may be unreadable.
        let unreadable = |(e, _): &(String, String)| e == "." || path == e || path.strip_prefix(e.as_str()).is_some_and(|rest| rest.starts_with('/'));
        if scan.skipped.contains(path) {
            r.changed.push(path.clone()); // was a regular file, now a link or special file
        } else if !r.errors.iter().any(unreadable) {
            missing.push(path);
        }
    }

    // New files only need hashing when something is missing, to spot moves and renames.
    let todo: Vec<&Entry> = scan.files.iter().filter(|f| !missing.is_empty() || known.contains_key(&f.path)).collect();
    let hashes = hash_all(&root, &todo, algo, threads, job)?;

    let mut gone: HashMap<Hash, Vec<&String>> = HashMap::new();
    for path in missing.into_iter().rev() {
        gone.entry(known[path]).or_default().push(path);
    }
    for f in &scan.files {
        let path = f.path.clone();
        match (known.get(&path), hashes.get(path.as_str())) {
            (Some(want), Some(Ok(got))) if want == got => r.matched.push(listing(&path, got)),
            (Some(_), Some(Ok(_))) => r.changed.push(path),
            (Some(_), Some(Err(e))) => r.errors.push((path, e.to_string())),
            // All empty files share one hash, so an empty file is never called moved.
            (None, Some(Ok(got))) if f.size > 0 => match gone.get_mut(got).and_then(Vec::pop) {
                Some(old) => r.moved.push((old.clone(), path)),
                None => r.new.push(path),
            },
            _ => r.new.push(path),
        }
    }
    r.ok = r.matched.len();
    r.missing = gone.into_values().flatten().cloned().collect();
    r.missing.sort();
    r.changed.sort();
    r.bytes = job.bytes.load(Relaxed);
    r.secs = start.elapsed().as_secs_f64();
    Ok(r)
}

/// Check one file and ignore everything else listed. The list may be of a whole folder, so
/// `sub/a.txt` matches a picked `/any/where/sub/a.txt`. Only the longest match counts:
/// falling back to a shorter one could pass a changed file as good.
fn check_file(root: &Path, file: &Entry, algo: Algo, known: &BTreeMap<String, Hash>, threads: usize, job: &Job) -> Result<Report, String> {
    let mut r = Report::default();
    let full = root.join(&file.path);
    let listed = known.keys().filter(|k| full.ends_with(k)).max_by_key(|k| k.len());
    let name = file.path.clone();
    for (_, hash) in hash_all(root, &[file], algo, threads, job)? {
        match (listed, hash) {
            (_, Err(e)) => r.errors.push((name.clone(), e.to_string())),
            (Some(k), Ok(got)) if known[k] == got => r.matched.push(listing(k, &got)),
            (Some(k), Ok(_)) => r.changed.push(k.clone()),
            (None, Ok(got)) => match known.iter().find(|(_, h)| file.size > 0 && **h == got) {
                Some((old, _)) => r.moved.push((old.clone(), name.clone())),
                None => r.new.push(name.clone()),
            },
        }
    }
    r.ok = r.matched.len();
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("tallysum-{}-{name}", std::process::id()));
            fs::create_dir_all(p.join("d/sub")).unwrap();
            Tmp(p)
        }
        fn put(&self, path: &str, data: impl AsRef<[u8]>) {
            fs::write(self.0.join("d").join(path), data).unwrap();
        }
        fn dir(&self) -> PathBuf {
            self.0.join("d")
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn save(target: &Path, out: &Path, algo: Algo, threads: usize, job: &Job) -> Result<usize, String> {
        let (info, hashes) = hash(target, algo, threads, job)?;
        hashes.write(out).map(|_| info.files)
    }
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn reports_every_kind_of_difference() {
        for (algo, threads) in [(Algo::Blake3, 0), (Algo::Sha256, 0), (Algo::Blake3, 1)] {
            let t = Tmp::new(&format!("all-{algo:?}-{threads}"));
            let (dir, job) = (t.dir(), Job::default());
            for f in ["same", "edit", "sub/gone", "sub/old", "empty"] {
                t.put(f, if f == "empty" { "" } else { f });
            }
            // Saved inside the folder on purpose: it must not show up as a new file.
            let sums = dir.join("sums.txt");
            assert_eq!(save(&dir, &sums, algo, threads, &job).unwrap(), 5);
            let r = check(&dir, &sums, threads, &job).unwrap();
            assert_eq!((r.ok, r.changed.len(), r.missing.len(), r.new.len(), r.moved.len(), r.errors.len()), (5, 0, 0, 0, 0, 0));

            // Saving again over it: the old checksum file must not list itself.
            save(&dir, &sums, algo, threads, &job).unwrap();
            let r = check(&dir, &sums, threads, &job).unwrap();
            assert_eq!((r.ok, r.missing.len(), r.new.len()), (5, 0, 0));

            t.put("edit", "EDIT"); // same size
            fs::remove_file(dir.join("sub/gone")).unwrap();
            fs::remove_file(dir.join("empty")).unwrap();
            fs::rename(dir.join("sub/old"), dir.join("renamed")).unwrap();
            t.put("sub/added", "added");
            t.put("empty2", "");
            let r = check(&dir, &sums, threads, &job).unwrap();
            assert_eq!(r.ok, 1);
            assert!(r.matched[0].ends_with("  same"));
            assert_eq!(r.changed, s(&["edit"]));
            assert_eq!(r.missing, s(&["empty", "sub/gone"]));
            assert_eq!(r.new, s(&["empty2", "sub/added"]));
            assert_eq!(r.moved, vec![("sub/old".to_string(), "renamed".to_string())]);
            let text = r.to_text(&dir, &sums);
            for line in ["1 matched, 1 changed, 2 missing, 2 new, 1 moved, 0 unreadable", "CHANGED    edit", "MOVED      sub/old -> renamed", &format!("MATCHED    {}", r.matched[0])] {
                assert!(text.lines().any(|l| l == line), "{line} not in:\n{text}");
            }
        }
    }

    #[test]
    fn big_file_split_across_cores_gives_the_standard_hash() {
        let t = Tmp::new("big");
        let data: Vec<u8> = (0..BIG as usize + 12345).map(|i| (i * 31 >> 7) as u8).collect();
        t.put("big", &data);
        let got = hash_file(&t.dir().join("big"), data.len() as u64, Algo::Blake3, &Job::default()).unwrap();
        assert_eq!(got, *blake3::hash(&data).as_bytes());
    }

    #[test]
    fn odd_names_survive_the_round_trip() {
        for name in ["a b", "back\\slash", "new\nline", "cr\r", "ünï", "x) = y", "#hash", "\\n"] {
            let line = format_line(Algo::Sha256, name, &[7; 32]);
            let (_, map) = parse(&line, Algo::Blake3).unwrap();
            assert_eq!(map.keys().next().unwrap(), name);
        }
    }

    #[test]
    fn reads_plain_files_and_rejects_damaged_ones() {
        let h = to_hex(&[0xab; 32]);
        let (algo, map) = parse(&format!("{h}  ./a/b\r\n{h} *c\n"), Algo::Sha256).unwrap();
        assert_eq!((algo, map.into_keys().collect::<Vec<_>>()), (Algo::Sha256, s(&["a/b", "c"])));
        let other = to_hex(&[1; 32]);
        for bad in ["", "hello", &h[1..], &format!("{h}  a\ngarbage"), &format!("{h}  a\n{other}  a"), &format!("{h}  a\nBLAKE3 (b) = {h}"), &format!("é{h}  a")] {
            assert!(parse(bad, Algo::Sha256).is_err(), "accepted {bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_is_an_error_not_missing_and_links_are_not_followed() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let t = Tmp::new("perm");
        let (dir, job, sums) = (t.dir(), Job::default(), t.0.join("sums"));
        for f in ["locked", "sub/inside", "tolink"] {
            t.put(f, f);
        }
        save(&dir, &sums, Algo::Blake3, 0, &job).unwrap();
        let mode = |p: &str, m| fs::set_permissions(dir.join(p), fs::Permissions::from_mode(m)).unwrap();
        fs::remove_file(dir.join("tolink")).unwrap();
        symlink("locked", dir.join("tolink")).unwrap();
        mode("locked", 0);
        mode("sub", 0);
        let r = check(&dir, &sums, 0, &job);
        mode("sub", 0o755);
        let r = r.unwrap();
        assert_eq!(r.errors.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["sub", "locked"]);
        assert_eq!((r.missing.len(), r.changed, r.skipped), (0, s(&["tolink"]), 1));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_picked_folder_is_not_all_missing() {
        use std::os::unix::fs::PermissionsExt;
        let t = Tmp::new("root");
        let (dir, job, sums) = (t.dir(), Job::default(), t.0.join("sums"));
        t.put("a", "a");
        t.put("sub/b", "b");
        save(&dir, &sums, Algo::Blake3, 0, &job).unwrap();
        let mode = |m| fs::set_permissions(&dir, fs::Permissions::from_mode(m)).unwrap();
        mode(0);
        let (checked, hashed) = (check(&dir, &sums, 0, &job), hash(&dir, Algo::Blake3, 0, &job));
        mode(0o755);
        let r = checked.unwrap();
        assert_eq!((r.ok, r.missing.len(), r.errors.len()), (0, 0, 1));
        assert_eq!(r.errors[0].0, ".");
        // The cause, not only that something failed.
        let denied = io::Error::from_raw_os_error(13).to_string();
        assert_eq!(r.errors[0].1, denied);
        assert_eq!(hashed.err().unwrap(), format!("Could not read {}: {denied}", dir.display()));
    }

    #[test]
    fn every_list_sent_to_the_ui_is_cut_but_keeps_its_total() {
        let n = PREVIEW + 1;
        let (one, two) = (vec![String::new(); n], vec![(String::new(), String::new()); n]);
        let r = Report { matched: one.clone(), changed: one.clone(), missing: one.clone(), new: one, moved: two.clone(), errors: two.clone(), ..Default::default() };
        let h = Hashed { algo: "", files: 0, preview: vec![], bytes: 0, errors: two, skipped: 0, secs: 0.0 };
        let (r_json, h_json) = (serde_json::to_value(&r).unwrap(), serde_json::to_value(&h).unwrap());
        for list in ["matched", "changed", "missing", "new", "moved", "errors"].map(|k| &r_json[k]).into_iter().chain([&h_json["errors"]]) {
            assert_eq!((list["total"].as_u64(), list["lines"].as_array().map(Vec::len)), (Some(n as u64), Some(PREVIEW)));
        }
        assert_eq!(r.to_text(Path::new(""), Path::new("")).lines().filter(|l| l.starts_with("MISSING")).count(), n);
    }

    #[test]
    fn says_when_the_algorithm_is_a_guess() {
        let t = Tmp::new("guess");
        let (dir, job) = (t.dir(), Job::default());
        t.put("a", "a");
        let (b3, sha) = (*blake3::hash(b"a").as_bytes(), sha2::Sha256::digest(b"a").into());
        for (name, text, ok, guess) in [
            ("p.txt", listing("a", &b3), 0, true),
            ("p.b3", listing("a", &b3), 1, false),
            ("q.txt", listing("a", &sha), 1, true),
            ("SHA256SUMS", listing("a", &sha), 1, false),
            ("tagged.txt", format_line(Algo::Blake3, "a", &b3), 1, false),
        ] {
            let sums = t.0.join(name);
            fs::write(&sums, text).unwrap();
            for target in [dir.clone(), dir.join("a")] {
                let r = check(&target, &sums, 0, &job).unwrap();
                assert_eq!((r.ok, r.algo.contains("assumed")), (ok, guess), "{name}: {}", r.algo);
            }
        }
    }

    #[test]
    fn byte_order_mark_and_own_entry_are_ignored() {
        let t = Tmp::new("own");
        let (dir, job) = (t.dir(), Job::default());
        t.put("a", "a");
        let own = listing("sums.sha256", &sha2::Sha256::digest(b"").into());
        t.put("sums.sha256", format!("\u{feff}{}\n{own}\n", listing("a", &sha2::Sha256::digest(b"a").into())));
        let r = check(&dir, &dir.join("sums.sha256"), 0, &job).unwrap();
        assert_eq!((r.ok, r.missing.len(), r.new.len(), r.changed.len()), (1, 0, 0, 0));
        // Nothing left to compare must not count as passed.
        t.put("sums.sha256", own);
        assert!(check(&dir, &dir.join("sums.sha256"), 0, &job).is_err());
    }

    #[test]
    fn huge_checksum_file_is_refused_unread() {
        let t = Tmp::new("huge");
        t.put("a", "a");
        let video = t.0.join("video.mp4");
        File::create(&video).unwrap().set_len(MAX_MANIFEST + 1).unwrap(); // takes no disk space
        let error = check(&t.dir(), &video, 0, &Job::default()).unwrap_err();
        assert!(error.contains("too big for a checksum file"), "{error}");
    }

    #[test]
    fn single_file() {
        let t = Tmp::new("single");
        let (dir, job, one, all) = (t.dir(), Job::default(), t.0.join("one"), t.0.join("all"));
        for f in ["x", "sub/x", "other"] {
            t.put(f, f);
        }
        let file = dir.join("sub/x");
        assert_eq!(save(&file, &one, Algo::Sha256, 0, &job).unwrap(), 1);
        assert!(fs::read_to_string(&one).unwrap().starts_with("SHA256 (x) = "));
        save(&dir, &all, Algo::Blake3, 0, &job).unwrap();
        // (ok, changed, missing, new, moved)
        let run = |file: &Path, sums: &Path| {
            let r = check(file, sums, 0, &job).unwrap();
            assert!(r.errors.is_empty());
            (r.ok, r.changed, r.missing.len(), r.new, r.moved)
        };
        let good = (1, vec![], 0, vec![], vec![]);
        assert_eq!(run(&file, &one), good);
        assert_eq!(run(&file, &all), good); // compared with sub/x, not with x

        fs::copy(&file, dir.join("copy")).unwrap();
        assert_eq!(run(&dir.join("copy"), &all), (0, vec![], 0, vec![], vec![("sub/x".into(), "copy".into())]));
        t.put("sub/x", "x"); // now equal to the other x: must still count as changed
        assert_eq!(run(&file, &all), (0, s(&["sub/x"]), 0, vec![], vec![]));
        t.put("unknown", "unknown");
        assert_eq!(run(&dir.join("unknown"), &all), (0, vec![], 0, s(&["unknown"]), vec![]));

        assert!(save(&file, &file, Algo::Blake3, 0, &job).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"x");
    }

    #[test]
    fn cancel_stops_and_writes_nothing() {
        let t = Tmp::new("cancel");
        t.put("a", "a");
        let job = Job::default();
        job.cancel();
        let entry = Entry { path: "a".into(), size: 1 };
        assert!(hash_all(&t.dir(), &[&entry], Algo::Blake3, 0, &job).is_err());
    }
}

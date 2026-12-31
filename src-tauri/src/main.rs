#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod checker;

use checker::{Algo, Hashed, Hashes, Job, Report};
use std::{
    fs::File, io::{self, Read, Seek, SeekFrom}, path::{Path, PathBuf},
    sync::{mpsc::{self, RecvTimeoutError}, Arc, Mutex}, thread, time::{Duration, Instant},
};
use tauri::{async_runtime::spawn_blocking, AppHandle, Manager, State};

/// Last result of each tab, for its Save button.
#[derive(Default)]
struct Results {
    hashes: Mutex<Option<Hashes>>,
    report: Mutex<Option<String>>,
}

/// The run that progress and cancel are about. Every run gets its own, so that one left
/// behind by a cancel cannot disturb the next.
type Current = Mutex<Arc<Job>>;

/// Does the work on another thread and stops waiting for it on cancel. A read from a failing
/// disk can block for minutes, and there is no way to interrupt it.
fn wait_for<T: Send + 'static>(job: Arc<Job>, work: impl FnOnce(&Job) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let (tx, rx) = mpsc::channel();
    let worker = job.clone();
    thread::spawn(move || tx.send(work(&worker)));
    let (mut seen, mut since, mut warn_at) = (job.snapshot(), Instant::now(), 10);
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Disconnected) => return Err("The run crashed, see the log".into()),
            Err(RecvTimeoutError::Timeout) if job.cancelled() => return Err("Cancelled".into()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = job.snapshot();
        if now != seen {
            (seen, since, warn_at) = (now, Instant::now(), 10);
        } else if since.elapsed().as_secs() >= warn_at {
            log::warn!("no data for {warn_at} s, the disk may be failing. Waiting for {:?}", job.reading());
            warn_at *= 2;
        }
    }
}

async fn run<T: Send + 'static>(current: State<'_, Current>, work: impl FnOnce(&Job) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let job = Arc::new(Job::default());
    *current.lock().unwrap() = job.clone();
    spawn_blocking(move || wait_for(job, work)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn hash(current: State<'_, Current>, results: State<'_, Results>, target: PathBuf, algo: Algo, threads: usize) -> Result<Hashed, String> {
    log::info!("generate: {target:?}, {algo:?}, threads {threads}");
    results.hashes.lock().unwrap().take();
    let (info, hashes) = run(current, move |job| checker::hash(&target, algo, threads, job)).await
        .inspect_err(|e| log::error!("generate: {e}"))?;
    results.hashes.lock().unwrap().replace(hashes);
    Ok(info)
}

#[tauri::command]
async fn check(current: State<'_, Current>, results: State<'_, Results>, target: PathBuf, manifest: PathBuf, threads: usize) -> Result<Report, String> {
    log::info!("validate: {target:?} against {manifest:?}, threads {threads}");
    results.report.lock().unwrap().take();
    let (report, text) = run(current, move |job| {
        checker::check(&target, &manifest, threads, job).map(|r| {
            log::info!("validate: {}", r.summary());
            let text = r.to_text(&target, &manifest);
            (r, text)
        })
    }).await.inspect_err(|e| log::error!("validate: {e}"))?;
    results.report.lock().unwrap().replace(text);
    Ok(report)
}

#[tauri::command(async)]
fn save_checksums(results: State<'_, Results>, out: PathBuf) -> Result<(), String> {
    results.hashes.lock().unwrap().as_ref().ok_or("Nothing to save, run first")?.write(&out)
}

#[tauri::command(async)]
fn save_report(results: State<'_, Results>, out: PathBuf) -> Result<(), String> {
    checker::write_atomic(&out, results.report.lock().unwrap().as_ref().ok_or("Nothing to save, run first")?.as_bytes())
}

/// Polled by the UI: [files done, files total, bytes done, bytes total].
#[tauri::command]
fn progress(current: State<'_, Current>) -> [u64; 4] {
    current.lock().unwrap().snapshot()
}

#[tauri::command(async)]
fn cancel(current: State<'_, Current>) {
    current.lock().unwrap().cancel();
    log::info!("cancel pressed");
}

/// Last `max` bytes of a text file, without the line that was cut in half.
fn tail(path: &Path, max: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(max);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(match text.split_once('\n') {
        Some((_, rest)) if start > 0 => rest.into(),
        _ => text.into(),
    })
}

/// For the Log panel: path of the log file and its end.
#[tauri::command(async)]
fn read_log(app: AppHandle) -> Result<(PathBuf, String), String> {
    let path = app.path().app_log_dir().map_err(|e| e.to_string())?.join(format!("{}.log", app.package_info().name));
    let text = tail(&path, 64 << 10).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((path, text))
}

/// Also log each file before it is read, to find the one a run hangs on.
#[tauri::command]
fn log_every_file(on: bool) {
    log::set_max_level(if on { log::LevelFilter::Trace } else { log::LevelFilter::Debug });
    log::info!("log every file: {on}");
}

/// Log to stdout and to a file, as a release build on Windows has no console.
/// The file holds this run of the app only: the one from the last start is deleted.
fn start_log(app: &AppHandle) {
    use tauri_plugin_log::{Builder, FileOpenStrategy, RotationStrategy};
    let plugin = Builder::new()
        .level(log::LevelFilter::Warn)
        .level_for("tallysum", log::LevelFilter::Trace) // held back by set_max_level, see log_every_file
        .file_open_strategy(FileOpenStrategy::Rotate)
        .rotation_strategy(RotationStrategy::KeepOne)
        // Beyond this the file starts over. Room for some 400,000 lines of "log every file".
        .max_file_size(50_000_000)
        .build();
    // Not registered on the Builder below: there an unwritable log folder would stop the app from starting.
    if let Err(e) = app.plugin(plugin) {
        eprintln!("No log file: {e}");
        return;
    }
    log::set_max_level(log::LevelFilter::Debug);
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        log::error!("{p}");
        default(p);
    }));
    log::info!(
        "TallySum {} on {} {}, {} cores, webview {}, log folder {:?}",
        env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH,
        std::thread::available_parallelism().map_or(0, |n| n.get()),
        tauri::webview_version().unwrap_or_else(|e| e.to_string()),
        app.path().app_log_dir().unwrap_or_default(),
    );
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            start_log(app.handle());
            Ok(())
        })
        .manage(Current::default())
        .manage(Results::default())
        .invoke_handler(tauri::generate_handler![hash, check, save_checksums, save_report, progress, cancel, read_log, log_every_file])
        .run(tauri::generate_context!())
        .expect("failed to start TallySum");
}

#[cfg(test)]
#[test]
fn tail_starts_at_a_whole_line() {
    let path = std::env::temp_dir().join(format!("tallysum-tail-{}", std::process::id()));
    std::fs::write(&path, "first\nünï\nlast\n").unwrap();
    let [all, cut, inside_a_letter] = [99, 7, 10].map(|max| tail(&path, max).unwrap());
    std::fs::remove_file(&path).unwrap();
    assert_eq!((&*all, &*cut, &*inside_a_letter), ("first\nünï\nlast\n", "last\n", "last\n"));
}

#[cfg(test)]
#[test]
fn cancel_works_while_a_read_is_stuck() {
    let job = Arc::new(Job::default());
    let (stop, start) = (job.clone(), Instant::now());
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        stop.cancel();
    });
    let result = wait_for(job, |_| -> Result<(), String> { loop { thread::park() } });
    assert_eq!(result, Err("Cancelled".into()));
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(wait_for(Arc::default(), |_| Ok(1)), Ok(1));
}

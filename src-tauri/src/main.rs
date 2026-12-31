#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod checker;

use checker::{Algo, Hashed, Hashes, Job, Report};
use std::{path::PathBuf, sync::{Arc, Mutex}};
use tauri::{async_runtime::spawn_blocking, State};

/// Last result of each tab, for its Save button.
#[derive(Default)]
struct Results {
    hashes: Mutex<Option<Hashes>>,
    report: Mutex<Option<String>>,
}

#[tauri::command]
async fn hash(job: State<'_, Arc<Job>>, results: State<'_, Results>, target: PathBuf, algo: Algo, threads: usize) -> Result<Hashed, String> {
    results.hashes.lock().unwrap().take();
    let job = job.inner().clone();
    let (info, hashes) = spawn_blocking(move || checker::hash(&target, algo, threads, &job)).await.map_err(|e| e.to_string())??;
    results.hashes.lock().unwrap().replace(hashes);
    Ok(info)
}

#[tauri::command]
async fn check(job: State<'_, Arc<Job>>, results: State<'_, Results>, target: PathBuf, manifest: PathBuf, threads: usize) -> Result<Report, String> {
    results.report.lock().unwrap().take();
    let job = job.inner().clone();
    let (report, text) = spawn_blocking(move || {
        checker::check(&target, &manifest, threads, &job).map(|r| {
            let text = r.to_text(&target, &manifest);
            (r, text)
        })
    }).await.map_err(|e| e.to_string())??;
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
fn progress(job: State<'_, Arc<Job>>) -> [u64; 4] {
    job.snapshot()
}

#[tauri::command]
fn cancel(job: State<'_, Arc<Job>>) {
    job.cancel();
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::new(Job::default()))
        .manage(Results::default())
        .invoke_handler(tauri::generate_handler![hash, check, save_checksums, save_report, progress, cancel])
        .run(tauri::generate_context!())
        .expect("failed to start TallySum");
}

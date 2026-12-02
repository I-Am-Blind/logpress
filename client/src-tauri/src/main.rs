//! The logpress desktop client: a window over a store.
//!
//! The window asks; this process turns each question into a `logpress`
//! command line (`args`), runs the engine (`engine`), and hands back what it
//! printed (`output`). Errors cross to the window as plain sentences.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod args;
mod engine;
mod output;
mod store;

use serde::Serialize;
use serde_json::Value;
use tauri::Manager;
use tauri_plugin_dialog::DialogExt;

use args::{FacetsRequest, QueryRequest, RangeRequest, WaterfallRequest};
use engine::Ticket;
use output::QueryOutput;

/// Runs blocking work off the window's thread, so a slow query never freezes
/// the interface.
async fn off_thread<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| format!("The engine call was interrupted: {e}"))?
}

#[derive(Debug, Serialize)]
struct EngineInfo {
    path: String,
    version: String,
}

/// Which engine the window is talking to.
#[tauri::command]
async fn engine_info() -> Result<EngineInfo, String> {
    off_thread(|| {
        let (path, version) = engine::version()?;
        Ok(EngineInfo {
            path: path.display().to_string(),
            version,
        })
    })
    .await
}

/// Opens the system's folder chooser. `None` when the person cancels.
#[tauri::command]
async fn choose_store(app: tauri::AppHandle) -> Result<Option<String>, String> {
    off_thread(move || {
        let picked = app
            .dialog()
            .file()
            .set_title("Choose a logpress store")
            .blocking_pick_folder();
        match picked {
            None => Ok(None),
            Some(p) => p
                .into_path()
                .map(|p| Some(p.display().to_string()))
                .map_err(|e| format!("That folder cannot be opened: {e}")),
        }
    })
    .await
}

/// Whether a folder can be opened as a store. The answer is a sentence when it
/// cannot.
#[tauri::command]
async fn check_store(store: String) -> Result<(), String> {
    off_thread(move || store::check(&store)).await
}

/// Runs the engine with `args` over a store that was opened, once its folder
/// is known to be still there. A request the engine would refuse is reported
/// first.
fn run_for(
    store: &str,
    args: Result<Vec<String>, String>,
    call: Option<Ticket>,
) -> Result<String, String> {
    let args = args?;
    store::still_there(store)?;
    engine::run(&args, call.as_ref())
}

/// Rows, counts, or both, for the filters given.
#[tauri::command]
async fn run_query(request: QueryRequest, call: Option<Ticket>) -> Result<QueryOutput, String> {
    off_thread(move || {
        output::parse_query(&run_for(&request.store, args::query_args(&request), call)?)
    })
    .await
}

/// The services or hosts in a window, and the time the store covers.
#[tauri::command]
async fn facets(request: FacetsRequest, call: Option<Ticket>) -> Result<Value, String> {
    off_thread(move || {
        output::parse_document(&run_for(&request.store, args::facets_args(&request), call)?)
    })
    .await
}

/// What the store holds and what it costs on disk.
#[tauri::command]
async fn stats(store: String, call: Option<Ticket>) -> Result<Value, String> {
    off_thread(move || output::parse_document(&run_for(&store, args::stats_args(&store), call)?))
        .await
}

/// Rows and errors per service over a window.
#[tauri::command]
async fn rate(request: RangeRequest, call: Option<Ticket>) -> Result<Value, String> {
    off_thread(move || {
        output::parse_document(&run_for(&request.store, args::rate_args(&request), call)?)
    })
    .await
}

/// Findings worth attention in a window, best first.
#[tauri::command]
async fn detect(request: RangeRequest, call: Option<Ticket>) -> Result<Vec<Value>, String> {
    off_thread(move || {
        output::parse_lines(&run_for(&request.store, args::detect_args(&request), call)?)
    })
    .await
}

/// One trace's spans and lines, as a tree.
#[tauri::command]
async fn waterfall(request: WaterfallRequest, call: Option<Ticket>) -> Result<Value, String> {
    off_thread(move || {
        output::parse_document(&run_for(
            &request.store,
            args::waterfall_args(&request),
            call,
        )?)
    })
    .await
}

/// Stops the runs of every question its owner asked before this one. A view
/// calls it when it no longer wants the answers it is waiting for.
#[tauri::command]
fn supersede(call: Ticket) {
    engine::RUNS.supersede(&call);
}

fn main() {
    let built = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let settings = app
                .path()
                .app_config_dir()
                .map_err(|e| format!("The client's configuration folder is unknown: {e}."))
                .and_then(|dir| engine::ensure_settings(&dir));
            engine::use_settings(settings);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            engine_info,
            choose_store,
            check_store,
            run_query,
            facets,
            stats,
            rate,
            detect,
            waterfall,
            supersede
        ])
        .build(tauri::generate_context!());
    let app = match built {
        Ok(app) => app,
        Err(e) => {
            eprintln!("logpress could not open its window: {e}");
            std::process::exit(1);
        }
    };
    // No engine run outlives the window: closing it, or quitting, stops them.
    app.run(|_, event| match event {
        tauri::RunEvent::WindowEvent {
            event: tauri::WindowEvent::Destroyed,
            ..
        }
        | tauri::RunEvent::ExitRequested { .. }
        | tauri::RunEvent::Exit => engine::RUNS.stop_all(),
        _ => {}
    });
}

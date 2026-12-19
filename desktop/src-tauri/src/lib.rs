use en3_recovery::bundle::{decrypt_path_monitored, encrypt_prepared_monitored, prepare_input};
use en3_recovery::modern::{
    choose_output, load_keyfile, migrate_en3_monitored, verify_file_monitored,
};
use en3_recovery::recover_file_monitored;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

#[derive(Default)]
struct AppState {
    running: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}
struct RunningGuard(Arc<AtomicBool>);
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OperationRequest {
    operation: String,
    input: String,
    password: String,
    new_password: Option<String>,
    output: Option<String>,
    keyfile: Option<String>,
    #[serde(default)]
    compress: bool,
    #[serde(default)]
    rename_existing: bool,
    #[serde(default)]
    save_password: bool,
    #[serde(default)]
    master_password: Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OperationResult {
    filename: String,
    original_size: u64,
    output: String,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressPayload {
    processed: u64,
    total: u64,
    percent: u8,
}

fn begin(state: &AppState) -> Result<RunningGuard, String> {
    state
        .running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| "已有任务正在执行".to_string())?;
    state.cancelled.store(false, Ordering::Release);
    Ok(RunningGuard(Arc::clone(&state.running)))
}
fn output_path(output: Option<&str>) -> Option<PathBuf> {
    output.filter(|v| !v.is_empty()).map(PathBuf::from)
}
fn map_error(error: impl std::fmt::Display) -> String {
    let message = error.to_string();
    if message.contains("Operation cancelled") {
        "操作已取消，未生成输出文件".into()
    } else if message.contains("requires a key file") {
        "此封装需要使用密钥文件，请选择密钥文件".into()
    } else if message.contains("without a key file") {
        "此封装未使用密钥文件，请留空密钥文件".into()
    } else if message.contains("Key file is empty") {
        "密钥文件为空，无法使用".into()
    } else {
        message
    }
}

#[tauri::command]
async fn execute_operation(
    window: WebviewWindow,
    state: tauri::State<'_, AppState>,
    request: OperationRequest,
) -> Result<OperationResult, String> {
    let input = PathBuf::from(&request.input);
    let guard = begin(&state)?;
    let cancelled = Arc::clone(&state.cancelled);
    let output = output_path(request.output.as_deref());
    let keyfile = request
        .keyfile
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(Path::new)
        .map(load_keyfile)
        .transpose()
        .map_err(map_error)?;
    let app_handle = window.app_handle().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        let digest = keyfile.as_deref();
        let prepared = if request.operation == "pack" {
            Some(prepare_input(&input, request.compress).map_err(map_error)?)
        } else {
            None
        };
        let total = prepared.as_ref().map_or_else(
            || input.metadata().map(|m| m.len()).unwrap_or(0),
            |p| p.stream_size(),
        );
        let mut last_emit = Instant::now() - Duration::from_millis(100);
        let mut last_percent = u8::MAX;
        let progress = move |processed: u64| {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Operation cancelled",
                ));
            }
            let percent = processed
                .saturating_mul(100)
                .checked_div(total)
                .unwrap_or(100)
                .min(100) as u8;
            if percent != last_percent
                && (processed == total || last_emit.elapsed() >= Duration::from_millis(60))
            {
                let _ = window.emit(
                    "operation-progress",
                    ProgressPayload {
                        processed,
                        total,
                        percent,
                    },
                );
                last_emit = Instant::now();
                last_percent = percent;
            }
            Ok(())
        };
        let result = match request.operation.as_str() {
            "pack" => encrypt_prepared_monitored(
                prepared.expect("prepared pack input"),
                &input,
                &request.password,
                digest,
                output.as_deref(),
                request.rename_existing,
                progress,
            ),
            "unpack" => decrypt_path_monitored(
                &input,
                &request.password,
                digest,
                output.as_deref(),
                request.rename_existing,
                progress,
            ),
            "verify" => verify_file_monitored(&input, &request.password, digest, progress),
            "recover" => {
                recover_file_monitored(&input, &request.password, output.as_deref(), progress).map(
                    |info| en3_recovery::modern::FileInfo {
                        filename: info.filename,
                        original_size: info.original_size,
                        output: info.output,
                    },
                )
            }
            "migrate" => {
                let new_password = request
                    .new_password
                    .as_deref()
                    .ok_or_else(|| "缺少新口令".to_string())?;
                let requested = output.unwrap_or_else(|| input.with_extension("bfq"));
                let destination =
                    choose_output(&requested, request.rename_existing).map_err(map_error)?;
                migrate_en3_monitored(
                    &input,
                    &request.password,
                    new_password,
                    digest,
                    Some(&destination),
                    progress,
                )
            }
            _ => return Err("不支持的操作".into()),
        }
        .map_err(map_error)?;
        if request.save_password && matches!(request.operation.as_str(), "pack" | "migrate") {
            let archive = result.output.to_string_lossy().into_owned();
            let password_to_save = if request.operation == "migrate" {
                request
                    .new_password
                    .clone()
                    .unwrap_or_else(|| request.password.clone())
            } else {
                request.password.clone()
            };
            let keyfile_path = request.keyfile.clone().filter(|value| !value.is_empty());
            let master = request
                .master_password
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_string();
            if master.is_empty() {
                return Err("封装已完成，但未提供统一密码，口令备份未写入".into());
            }
            record_history(
                &app_handle,
                &archive,
                &request.input,
                &password_to_save,
                &master,
                keyfile_path,
            )
            .map_err(|error| format!("封装已完成，但口令备份写入失败：{error}"))?;
        }
        Ok(OperationResult {
            filename: result.filename,
            original_size: result.original_size,
            output: result.output.to_string_lossy().into_owned(),
        })
    })
    .await
    .map_err(|error| format!("任务执行失败：{error}"))?
}

#[tauri::command]
fn cancel_operation(state: tauri::State<'_, AppState>) {
    if state.running.load(Ordering::Acquire) {
        state.cancelled.store(true, Ordering::Release);
    }
}

static HISTORY_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static HISTORY_SEQ: AtomicU64 = AtomicU64::new(0);

/// Non-secret index entry. Passwords themselves only live inside encrypted .pwd sidecars.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryEntry {
    id: String,
    archive_path: String,
    sidecar_path: String,
    archive_name: String,
    source_name: String,
    created_at_ms: u64,
    archive_size: u64,
    keyfile_path: Option<String>,
    archive_exists: bool,
    sidecar_exists: bool,
}

#[derive(Deserialize, Serialize)]
struct SidecarPayload {
    password: String,
}

fn history_file(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("无法定位历史索引目录：{error}"))?;
    fs::create_dir_all(&dir).map_err(|error| format!("无法创建历史索引目录：{error}"))?;
    Ok(dir.join("history-index.json"))
}

fn lock_history() -> std::sync::MutexGuard<'static, ()> {
    HISTORY_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_entries(path: &Path, entries: &[HistoryEntry]) -> Result<(), String> {
    let data = serde_json::to_vec_pretty(entries).map_err(|error| error.to_string())?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, data).map_err(|error| format!("索引写入失败：{error}"))?;
    fs::rename(&temp, path).map_err(|error| format!("索引保存失败：{error}"))
}

fn read_entries(path: &Path) -> Vec<HistoryEntry> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn file_name_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

fn sidecar_for(archive: &str) -> PathBuf {
    PathBuf::from(format!("{archive}.pwd"))
}

fn encrypt_payload_to(target: &Path, password: &str, master: &str) -> Result<(), String> {
    let plain = serde_json::to_vec(&SidecarPayload {
        password: password.to_string(),
    })
    .map_err(|error| error.to_string())?;
    let temp = target.with_extension("pwd.tmp");
    {
        let mut input = plain.as_slice();
        let mut output =
            fs::File::create(&temp).map_err(|error| format!("无法写入口令备份文件：{error}"))?;
        en3_recovery::modern::encrypt(
            &mut input,
            &mut output,
            master,
            None,
            "backup.json",
            plain.len() as u64,
        )
        .map_err(|error| format!("口令备份加密失败：{error}"))?;
    }
    fs::rename(&temp, target).map_err(|error| format!("口令备份保存失败：{error}"))
}

fn read_sidecar_password(sidecar: &str, master: &str) -> Result<String, String> {
    let bytes =
        fs::read(sidecar).map_err(|error| format!("口令备份文件不存在或无法读取：{error}"))?;
    let mut input = bytes.as_slice();
    let mut plain: Vec<u8> = Vec::new();
    en3_recovery::modern::decrypt(&mut input, &mut plain, master, None)
        .map_err(|_| "统一密码不正确，或备份文件已损坏".to_string())?;
    let payload: SidecarPayload =
        serde_json::from_slice(&plain).map_err(|_| "备份内容格式无法识别".to_string())?;
    Ok(payload.password)
}

fn record_history(
    app: &AppHandle,
    archive: &str,
    source: &str,
    password: &str,
    master: &str,
    keyfile: Option<String>,
) -> Result<(), String> {
    write_sidecar_at(&sidecar_for(archive), password, master)?;
    let path = history_file(app)?;
    let _guard = lock_history();
    let mut entries = read_entries(&path);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = HISTORY_SEQ.fetch_add(1, Ordering::Relaxed);
    entries.retain(|entry| entry.archive_path != archive);
    entries.insert(
        0,
        HistoryEntry {
            id: format!("{now:x}-{seq:x}"),
            archive_path: archive.to_string(),
            sidecar_path: sidecar_for(archive).to_string_lossy().into_owned(),
            archive_name: file_name_of(archive),
            source_name: file_name_of(source),
            created_at_ms: now,
            archive_size: fs::metadata(archive).map(|m| m.len()).unwrap_or(0),
            keyfile_path: keyfile,
            archive_exists: true,
            sidecar_exists: true,
        },
    );
    entries.truncate(5000);
    write_entries(&path, &entries)
}

fn write_sidecar_at(sidecar: &Path, password: &str, master: &str) -> Result<(), String> {
    encrypt_payload_to(sidecar, password, master)
}

#[tauri::command]
fn list_history(app: AppHandle) -> Result<Vec<HistoryEntry>, String> {
    let path = history_file(&app)?;
    let _guard = lock_history();
    let mut entries = read_entries(&path);
    for entry in &mut entries {
        entry.archive_exists = Path::new(&entry.archive_path).is_file();
        entry.sidecar_exists = Path::new(&entry.sidecar_path).is_file();
        if entry.archive_exists {
            entry.archive_size = fs::metadata(&entry.archive_path)
                .map(|m| m.len())
                .unwrap_or(entry.archive_size);
        }
    }
    Ok(entries)
}

#[tauri::command]
fn read_history_password(path: String, master_password: String) -> Result<String, String> {
    read_sidecar_password(&path, &master_password)
}

#[tauri::command]
fn rekey_history(
    app: AppHandle,
    current_password: String,
    new_password: String,
) -> Result<usize, String> {
    if new_password.trim().is_empty() {
        return Err("新的统一密码不能为空".into());
    }
    let path = history_file(&app)?;
    let _guard = lock_history();
    let entries = read_entries(&path);
    let mut updated = 0;
    for entry in entries
        .iter()
        .filter(|entry| Path::new(&entry.sidecar_path).is_file())
    {
        let plain_password = read_sidecar_password(&entry.sidecar_path, &current_password)?;
        write_sidecar_at(
            Path::new(&entry.sidecar_path),
            &plain_password,
            &new_password,
        )?;
        updated += 1;
    }
    Ok(updated)
}

#[tauri::command]
fn delete_history_entry(app: AppHandle, id: String, remove_files: bool) -> Result<(), String> {
    let path = history_file(&app)?;
    let _guard = lock_history();
    let mut entries = read_entries(&path);
    if remove_files {
        if let Some(entry) = entries.iter().find(|entry| entry.id == id) {
            let _ = fs::remove_file(&entry.sidecar_path);
        }
    }
    entries.retain(|entry| entry.id != id);
    write_entries(&path, &entries)
}

#[tauri::command]
fn clear_history(app: AppHandle, remove_files: bool) -> Result<(), String> {
    let path = history_file(&app)?;
    let _guard = lock_history();
    if remove_files {
        for entry in read_entries(&path) {
            let _ = fs::remove_file(&entry.sidecar_path);
        }
    }
    write_entries(&path, &[])
}

#[tauri::command]
fn reveal_history_path(app: AppHandle, target: Option<String>, folder_only: bool) {
    let fallback;
    let target = match target.as_deref().filter(|value| !value.is_empty()) {
        Some(value) => value,
        None => {
            fallback = app
                .path()
                .app_data_dir()
                .map(|dir| dir.to_string_lossy().into_owned())
                .unwrap_or_default();
            fallback.as_str()
        }
    };
    #[cfg(windows)]
    {
        if folder_only {
            let _ = std::process::Command::new("explorer").arg(target).spawn();
        } else {
            let _ = std::process::Command::new("explorer")
                .arg("/select,")
                .arg(target)
                .spawn();
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if !folder_only {
            cmd.arg("-R");
        }
        let _ = cmd.arg(target).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target_path = Path::new(target);
        let folder = if folder_only {
            target_path
        } else {
            target_path.parent().unwrap_or(target_path)
        };
        let _ = std::process::Command::new("xdg-open").arg(folder).spawn();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            execute_operation,
            cancel_operation,
            list_history,
            read_history_password,
            rekey_history,
            delete_history_entry,
            clear_history,
            reveal_history_path
        ])
        .run(tauri::generate_context!())
        .expect("error while running BFQ desktop application");
}

use crate::{
    persistence_storage::app_state_dir,
    ui_event_channel::{Sender, send_ui_event},
    ui_events::UiEvent,
};
use anyhow::Context;
use kuroya_core::{
    LspServerConfig,
    lsp_registry::{lsp_binary_path, registry_entry_for},
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::io::AsyncWriteExt;

pub(crate) const LSP_RELEASE_DOWNLOAD_BASE: &str =
    "https://github.com/kaevris/kuroya/releases/download/lsps";
const LSP_RELEASE_DOWNLOAD_PATH_PREFIX: &str = "/kaevris/kuroya/releases/download/lsps/";
const LSP_DOWNLOAD_USER_AGENT: &str = concat!("Kuroya/", env!("CARGO_PKG_VERSION"));
const LSP_DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const LSP_DOWNLOAD_CHUNK_CHANNEL_DEPTH: usize = 16;
pub(crate) const LSP_DOWNLOAD_PROGRESS_INTERVAL: Duration = Duration::from_millis(500);
const LSP_BUNDLES_DIR_NAME: &str = "lsps";
const LSP_BUNDLE_PART_FILE_NAME: &str = "download.part";
const LSP_BUNDLE_INSTALLED_MARKER_FILE_NAME: &str = "installed.json";
const LSP_ARCHIVE_ENTRY_PATH_MAX_CHARS: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LspInstallFailure {
    Shell { detail: String },
    Verify { detail: String },
    Download { detail: String },
    Checksum { detail: String },
    MissingAsset { detail: String },
    Extract { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoBundleInstall {
    pub(crate) id: String,
    pub(crate) asset: String,
    pub(crate) launch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstalledLspBundle {
    pub(crate) asset: String,
    pub(crate) launch: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RustInstallDecision {
    Rustup,
    RepoDownload,
}

pub(crate) fn lsp_release_asset_url(asset: &str) -> String {
    format!("{LSP_RELEASE_DOWNLOAD_BASE}/{asset}")
}

pub(crate) fn lsp_release_checksum_url(asset: &str) -> String {
    format!("{}/{asset}.sha256", LSP_RELEASE_DOWNLOAD_BASE)
}

pub(crate) fn lsp_download_url_is_pinned(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = match authority.rsplit_once('@') {
        Some((_userinfo, host)) => host,
        None => authority,
    };
    let host = host.split(':').next().unwrap_or(host);
    if host.eq_ignore_ascii_case("objects.githubusercontent.com") {
        return true;
    }
    if !host.eq_ignore_ascii_case("github.com") {
        return false;
    }
    let Some(path) = rest.get(authority_end..) else {
        return false;
    };
    path.starts_with(LSP_RELEASE_DOWNLOAD_PATH_PREFIX)
}

pub(crate) fn lsp_bundles_dir() -> PathBuf {
    app_state_dir().join(LSP_BUNDLES_DIR_NAME)
}

pub(crate) fn lsp_bundle_dir(id: &str) -> PathBuf {
    lsp_bundles_dir().join(id)
}

fn lsp_bundle_part_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir.join(LSP_BUNDLE_PART_FILE_NAME)
}

fn lsp_bundle_marker_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir.join(LSP_BUNDLE_INSTALLED_MARKER_FILE_NAME)
}

pub(crate) fn lsp_bundle_binary_path(bundle_dir: &Path, launch: &str) -> PathBuf {
    let mut path = bundle_dir.to_path_buf();
    path.extend(launch.split('/'));
    #[cfg(windows)]
    path.as_mut_os_string().push(".exe");
    path
}

pub(crate) fn read_installed_lsp_bundle(bundle_dir: &Path) -> Option<InstalledLspBundle> {
    let text = std::fs::read_to_string(lsp_bundle_marker_path(bundle_dir)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_installed_lsp_bundle(
    bundle_dir: &Path,
    bundle: &InstalledLspBundle,
) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(bundle)?;
    std::fs::write(lsp_bundle_marker_path(bundle_dir), text).with_context(|| {
        format!(
            "could not write {}",
            lsp_bundle_marker_path(bundle_dir).display()
        )
    })
}

pub(crate) fn lsp_bundle_command_override(config: &LspServerConfig) -> Option<PathBuf> {
    let definition = registry_entry_for(&config.language)?;
    if !definition.supports_repo_download() || definition.launch != config.command {
        return None;
    }
    let bundle_dir = lsp_bundle_dir(&definition.id);
    let bundle = read_installed_lsp_bundle(&bundle_dir)?;
    if bundle.launch != definition.bundle_launch() {
        return None;
    }
    let binary = lsp_bundle_binary_path(&bundle_dir, &bundle.launch);
    binary.is_file().then_some(binary)
}

pub(crate) fn resolved_lsp_server_command(config: &LspServerConfig) -> String {
    lsp_bundle_command_override(config)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| spawnable_lsp_command(&config.command))
}

/// Windows only starts `.exe` files by bare name, so npm's `.cmd` shims have to
/// be spawned by their full path.
pub(crate) fn spawnable_lsp_command(command: &str) -> String {
    if cfg!(windows)
        && let Some(path) = lsp_binary_path(command)
    {
        return path.to_string_lossy().into_owned();
    }
    command.to_owned()
}

/// Keeps console programs from opening a console window on Windows.
pub(crate) fn hide_console_window(
    command: &mut tokio::process::Command,
) -> &mut tokio::process::Command {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

pub(crate) fn rust_install_decision(rustup_available: bool) -> RustInstallDecision {
    if rustup_available {
        RustInstallDecision::Rustup
    } else {
        RustInstallDecision::RepoDownload
    }
}

pub(crate) async fn detect_rustup() -> bool {
    matches!(
        hide_console_window(&mut tokio::process::Command::new("rustup"))
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await,
        Ok(output) if output.status.success()
    )
}

pub(crate) async fn download_and_install_lsp_bundle(
    install: &RepoBundleInstall,
    bytes_downloaded: Arc<AtomicU64>,
) -> Result<PathBuf, LspInstallFailure> {
    let asset_url = lsp_release_asset_url(&install.asset);
    let checksum_url = lsp_release_checksum_url(&install.asset);
    if !lsp_download_url_is_pinned(&asset_url) || !lsp_download_url_is_pinned(&checksum_url) {
        return Err(LspInstallFailure::Download {
            detail: format!(
                "{} is not hosted on the pinned Kuroya lsps release",
                install.asset
            ),
        });
    }
    let client = reqwest::Client::builder()
        .user_agent(LSP_DOWNLOAD_USER_AGENT)
        .connect_timeout(LSP_DOWNLOAD_CONNECT_TIMEOUT)
        .read_timeout(crate::update_checker::DOWNLOAD_STALL_TIMEOUT)
        .build()
        .map_err(|error| LspInstallFailure::Download {
            detail: format!("could not create download client: {error}"),
        })?;
    let expected_checksum =
        fetch_lsp_bundle_checksum(&client, &checksum_url, &install.asset).await?;
    let bundle_dir = lsp_bundle_dir(&install.id);
    reset_lsp_bundle_dir(&bundle_dir)?;
    let response =
        client
            .get(&asset_url)
            .send()
            .await
            .map_err(|error| LspInstallFailure::Download {
                detail: format!("could not download {}: {error}", install.asset),
            })?;
    let mut response = lsp_download_response(response, &install.asset)?;
    let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel(LSP_DOWNLOAD_CHUNK_CHANNEL_DEPTH);
    let chunk_error_context = install.asset.clone();
    tokio::spawn(async move {
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if chunk_tx.send(Ok(chunk.to_vec())).await.is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(error) => {
                    let _ = chunk_tx
                        .send(Err(anyhow::Error::new(error)
                            .context(format!("could not read {chunk_error_context}"))))
                        .await;
                    return;
                }
            }
        }
    });
    let archive_path = finalize_lsp_download(
        &bundle_dir,
        &install.asset,
        chunk_rx,
        &expected_checksum,
        &bytes_downloaded,
    )
    .await?;
    match activate_lsp_archive(&bundle_dir, &archive_path, &install.launch).await {
        Ok(binary_path) => Ok(binary_path),
        Err(failure) => {
            let _ = std::fs::remove_file(&archive_path);
            Err(failure)
        }
    }
}

/// Records a verified bundle as installed, or deletes it so that a server that
/// does not start is offered for install again.
pub(crate) fn finish_lsp_bundle_install(
    install: &RepoBundleInstall,
    verified: Result<(), LspInstallFailure>,
) -> Result<(), LspInstallFailure> {
    finish_lsp_bundle_install_in(&lsp_bundle_dir(&install.id), install, verified)
}

fn finish_lsp_bundle_install_in(
    bundle_dir: &Path,
    install: &RepoBundleInstall,
    verified: Result<(), LspInstallFailure>,
) -> Result<(), LspInstallFailure> {
    let result = verified.and_then(|()| {
        write_installed_lsp_bundle(
            bundle_dir,
            &InstalledLspBundle {
                asset: install.asset.clone(),
                launch: install.launch.clone(),
            },
        )
        .map_err(|error| LspInstallFailure::Extract {
            detail: error.to_string(),
        })
    });
    if result.is_err() {
        let _ = std::fs::remove_dir_all(bundle_dir);
    }
    result
}

fn reset_lsp_bundle_dir(bundle_dir: &Path) -> Result<(), LspInstallFailure> {
    match std::fs::remove_dir_all(bundle_dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(LspInstallFailure::Download {
                detail: format!("could not clear {}: {error}", bundle_dir.display()),
            });
        }
        _ => {}
    }
    std::fs::create_dir_all(bundle_dir).map_err(|error| LspInstallFailure::Download {
        detail: format!("could not create {}: {error}", bundle_dir.display()),
    })
}

async fn fetch_lsp_bundle_checksum(
    client: &reqwest::Client,
    sidecar_url: &str,
    asset_name: &str,
) -> Result<String, LspInstallFailure> {
    let response =
        client
            .get(sidecar_url)
            .send()
            .await
            .map_err(|error| LspInstallFailure::Download {
                detail: format!("could not download the checksum for {asset_name}: {error}"),
            })?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(LspInstallFailure::MissingAsset {
            detail: format!("the checksum sidecar for {asset_name} was not found"),
        });
    }
    let response = response
        .error_for_status()
        .map_err(|error| LspInstallFailure::Download {
            detail: format!("checksum download failed for {asset_name}: {error}"),
        })?;
    let text = response
        .text()
        .await
        .map_err(|error| LspInstallFailure::Download {
            detail: format!("could not read the checksum for {asset_name}: {error}"),
        })?;
    crate::update_checker::checksum_from_sidecar_text(&text).ok_or_else(|| {
        LspInstallFailure::Checksum {
            detail: format!("could not parse the checksum sidecar for {asset_name}"),
        }
    })
}

fn lsp_download_response(
    response: reqwest::Response,
    asset_name: &str,
) -> Result<reqwest::Response, LspInstallFailure> {
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(LspInstallFailure::MissingAsset {
            detail: format!("{asset_name} was not found on the lsps release"),
        });
    }
    response
        .error_for_status()
        .map_err(|error| LspInstallFailure::Download {
            detail: format!("download failed for {asset_name}: {error}"),
        })
}

async fn finalize_lsp_download(
    bundle_dir: &Path,
    asset_name: &str,
    mut chunks: tokio::sync::mpsc::Receiver<anyhow::Result<Vec<u8>>>,
    expected_checksum: &str,
    bytes_downloaded: &AtomicU64,
) -> Result<PathBuf, LspInstallFailure> {
    let part_path = lsp_bundle_part_path(bundle_dir);
    let archive_path = bundle_dir.join(asset_name);
    let result = async {
        stream_lsp_download_chunks(&mut chunks, &part_path, bytes_downloaded).await?;
        let actual_checksum =
            crate::update_checker::file_sha256_hex(&part_path).map_err(|error| {
                LspInstallFailure::Download {
                    detail: error.to_string(),
                }
            })?;
        if !actual_checksum.eq_ignore_ascii_case(expected_checksum) {
            return Err(LspInstallFailure::Checksum {
                detail: format!("checksum mismatch for {asset_name}"),
            });
        }
        std::fs::rename(&part_path, &archive_path).map_err(|error| {
            LspInstallFailure::Download {
                detail: format!("could not finalize {}: {error}", archive_path.display()),
            }
        })?;
        Ok(archive_path)
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&part_path);
    }
    result
}

async fn stream_lsp_download_chunks(
    chunks: &mut tokio::sync::mpsc::Receiver<anyhow::Result<Vec<u8>>>,
    part_path: &Path,
    bytes_downloaded: &AtomicU64,
) -> Result<(), LspInstallFailure> {
    let mut file =
        tokio::fs::File::create(part_path)
            .await
            .map_err(|error| LspInstallFailure::Download {
                detail: format!("could not create {}: {error}", part_path.display()),
            })?;
    let result = write_lsp_download_chunks(chunks, part_path, &mut file, bytes_downloaded).await;
    crate::update_checker::close_download_file(file).await;
    result
}

async fn write_lsp_download_chunks(
    chunks: &mut tokio::sync::mpsc::Receiver<anyhow::Result<Vec<u8>>>,
    part_path: &Path,
    file: &mut tokio::fs::File,
    bytes_downloaded: &AtomicU64,
) -> Result<(), LspInstallFailure> {
    let mut total_bytes = 0u64;
    while let Some(chunk) = chunks.recv().await {
        let chunk = chunk.map_err(|error| LspInstallFailure::Download {
            detail: format!("could not stream {}: {error}", part_path.display()),
        })?;
        file.write_all(&chunk)
            .await
            .map_err(|error| LspInstallFailure::Download {
                detail: format!("could not write {}: {error}", part_path.display()),
            })?;
        total_bytes += chunk.len() as u64;
        bytes_downloaded.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    file.flush()
        .await
        .map_err(|error| LspInstallFailure::Download {
            detail: format!("could not flush {}: {error}", part_path.display()),
        })?;
    if total_bytes == 0 {
        return Err(LspInstallFailure::Download {
            detail: format!("{} downloaded no data", part_path.display()),
        });
    }
    Ok(())
}

async fn activate_lsp_archive(
    bundle_dir: &Path,
    archive_path: &Path,
    launch: &str,
) -> Result<PathBuf, LspInstallFailure> {
    let entries = list_archive_entries(archive_path).await?;
    if let Some(entry) = entries
        .iter()
        .find(|entry| lsp_archive_entry_escapes_target(entry))
    {
        return Err(LspInstallFailure::Extract {
            detail: format!("archive entry {entry:?} escapes the install directory"),
        });
    }
    extract_lsp_archive(archive_path, bundle_dir).await?;
    let binary_path = lsp_bundle_binary_path(bundle_dir, launch);
    if !binary_path.is_file() {
        return Err(LspInstallFailure::Extract {
            detail: format!("the archive did not contain {launch}"),
        });
    }
    let _ = std::fs::remove_file(archive_path);
    Ok(binary_path)
}

pub(crate) fn lsp_archive_entry_escapes_target(entry: &str) -> bool {
    if entry.chars().count() > LSP_ARCHIVE_ENTRY_PATH_MAX_CHARS {
        return true;
    }
    let normalized = entry.replace('\\', "/");
    if normalized.trim().is_empty() || normalized.starts_with('/') {
        return true;
    }
    if normalized.contains(':') {
        return true;
    }
    normalized.split('/').any(|component| component == "..")
}

async fn list_archive_entries(archive_path: &Path) -> Result<Vec<String>, LspInstallFailure> {
    #[cfg(windows)]
    {
        let script = powershell_list_script(archive_path);
        let output = run_windows_powershell(&script).await?;
        if !output.status.success() {
            return Err(LspInstallFailure::Extract {
                detail: format!(
                    "could not list {}: {}",
                    archive_path.display(),
                    windows_stderr_tail(&output)
                ),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    }
    #[cfg(not(windows))]
    {
        let output = tokio::process::Command::new("tar")
            .args(["-tzf"])
            .arg(archive_path)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|error| LspInstallFailure::Extract {
                detail: format!("could not run tar: {error}"),
            })?;
        if !output.status.success() {
            return Err(LspInstallFailure::Extract {
                detail: format!("could not list {}", archive_path.display()),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

async fn extract_lsp_archive(
    archive_path: &Path,
    target_dir: &Path,
) -> Result<(), LspInstallFailure> {
    #[cfg(windows)]
    {
        let script = powershell_extract_script(archive_path, target_dir);
        let output = run_windows_powershell(&script).await?;
        if !output.status.success() {
            return Err(LspInstallFailure::Extract {
                detail: format!(
                    "could not extract {}: {}",
                    archive_path.display(),
                    windows_stderr_tail(&output)
                ),
            });
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let output = tokio::process::Command::new("tar")
            .args(["-xzf"])
            .arg(archive_path)
            .arg("-C")
            .arg(target_dir)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|error| LspInstallFailure::Extract {
                detail: format!("could not run tar: {error}"),
            })?;
        if !output.status.success() {
            return Err(LspInstallFailure::Extract {
                detail: format!("could not extract {}", archive_path.display()),
            });
        }
        Ok(())
    }
}

#[cfg(windows)]
async fn run_windows_powershell(script: &str) -> Result<std::process::Output, LspInstallFailure> {
    hide_console_window(&mut tokio::process::Command::new("powershell"))
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|error| LspInstallFailure::Extract {
            detail: format!("could not run PowerShell: {error}"),
        })
}

#[cfg(any(windows, test))]
fn powershell_list_script(archive_path: &Path) -> String {
    format!(
        "Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::OpenRead({}).Entries.FullName",
        powershell_single_quoted(archive_path)
    )
}

#[cfg(any(windows, test))]
fn powershell_extract_script(archive_path: &Path, target_dir: &Path) -> String {
    format!(
        "$ProgressPreference = 'SilentlyContinue'; Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
        powershell_single_quoted(archive_path),
        powershell_single_quoted(target_dir)
    )
}

/// Returns the path as a PowerShell string literal, quotes included.
#[cfg(any(windows, test))]
fn powershell_single_quoted(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

#[cfg(windows)]
fn windows_stderr_tail(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail = stderr
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(160)
        .collect::<String>();
    if tail.is_empty() {
        "unknown PowerShell error".to_owned()
    } else {
        tail
    }
}

pub(crate) fn spawn_lsp_download_progress_task(
    tx: Sender<UiEvent>,
    bytes_downloaded: Arc<AtomicU64>,
    language: String,
    display_name: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(LSP_DOWNLOAD_PROGRESS_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        let mut last_reported = 0u64;
        loop {
            interval.tick().await;
            let bytes = bytes_downloaded.load(Ordering::Relaxed);
            if bytes == last_reported {
                continue;
            }
            last_reported = bytes;
            if !send_ui_event(
                &tx,
                UiEvent::LspInstallProgress {
                    language: language.clone(),
                    display_name: display_name.clone(),
                    bytes_downloaded: bytes,
                },
            ) {
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        InstalledLspBundle, LspInstallFailure, RepoBundleInstall, RustInstallDecision,
        finalize_lsp_download, finish_lsp_bundle_install_in, lsp_archive_entry_escapes_target,
        lsp_bundle_binary_path, lsp_bundle_command_override, lsp_bundle_dir, lsp_bundles_dir,
        lsp_download_url_is_pinned, lsp_release_asset_url, lsp_release_checksum_url,
        powershell_extract_script, powershell_list_script, read_installed_lsp_bundle,
        reset_lsp_bundle_dir, resolved_lsp_server_command, rust_install_decision,
        write_installed_lsp_bundle,
    };
    use kuroya_core::{LspServerConfig, lsp_registry::registry_entry_for};
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
    };
    use tokio::runtime::Runtime;

    fn lsp_server_config(language: &str, command: &str) -> LspServerConfig {
        LspServerConfig {
            language: language.to_owned(),
            command: command.to_owned(),
            args: Vec::new(),
            extensions: Vec::new(),
            root_markers: Vec::new(),
            enabled: false,
        }
    }

    fn unique_bundle_sandbox(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "kuroya-lsp-installer-{name}-{}-{nanos}",
            std::process::id()
        ))
    }

    async fn test_chunk_receiver(
        chunks: Vec<anyhow::Result<Vec<u8>>>,
    ) -> tokio::sync::mpsc::Receiver<anyhow::Result<Vec<u8>>> {
        let (tx, rx) = tokio::sync::mpsc::channel(chunks.len().max(1));
        for chunk in chunks {
            tx.send(chunk).await.expect("chunk should send");
        }
        rx
    }

    #[test]
    fn download_url_pin_accepts_only_the_pinned_lsps_release_urls() {
        assert!(lsp_download_url_is_pinned(&lsp_release_asset_url(
            "lsp-gopls-windows-x64.zip"
        )));
        assert!(lsp_download_url_is_pinned(&lsp_release_checksum_url(
            "lsp-gopls-windows-x64.zip"
        )));
        assert!(lsp_download_url_is_pinned(
            "https://objects.githubusercontent.com/signed-asset-path"
        ));
        assert!(lsp_download_url_is_pinned(
            "https://GITHUB.com/kaevris/kuroya/releases/download/lsps/lsp-gopls-windows-x64.zip"
        ));
        assert!(lsp_download_url_is_pinned(
            "https://github.com:443/kaevris/kuroya/releases/download/lsps/lsp-gopls-linux-x64.tar.gz"
        ));
    }

    #[test]
    fn download_url_pin_rejects_foreign_hosts_schemes_and_paths() {
        assert!(!lsp_download_url_is_pinned(
            "http://github.com/kaevris/kuroya/releases/download/lsps/lsp-gopls-windows-x64.zip"
        ));
        assert!(!lsp_download_url_is_pinned(
            "https://evil.test/kaevris/kuroya/releases/download/lsps/lsp-gopls-windows-x64.zip"
        ));
        assert!(!lsp_download_url_is_pinned(
            "https://github.com/kaevris/other/releases/download/lsps/lsp-gopls-windows-x64.zip"
        ));
        assert!(!lsp_download_url_is_pinned(
            "https://github.com/kaevris/kuroya/releases/download/v0.2.0/Kuroya-Setup.exe"
        ));
        assert!(!lsp_download_url_is_pinned(
            "https://github.com/kaevris/kuroya/releases/tag/lsps"
        ));
        assert!(!lsp_download_url_is_pinned("https://github.com"));
        assert!(!lsp_download_url_is_pinned("not a url"));
    }

    #[test]
    fn release_urls_are_built_from_the_pinned_base() {
        assert_eq!(
            lsp_release_asset_url("lsp-marksman-macos-x64.tar.gz"),
            "https://github.com/kaevris/kuroya/releases/download/lsps/lsp-marksman-macos-x64.tar.gz"
        );
        assert_eq!(
            lsp_release_checksum_url("lsp-clangd-linux-x64.tar.gz"),
            "https://github.com/kaevris/kuroya/releases/download/lsps/lsp-clangd-linux-x64.tar.gz.sha256"
        );
    }

    #[test]
    fn archive_entries_escaping_the_target_are_rejected() {
        assert!(lsp_archive_entry_escapes_target("../evil.exe"));
        assert!(lsp_archive_entry_escapes_target("..\\evil.exe"));
        assert!(lsp_archive_entry_escapes_target("bin/../../evil.exe"));
        assert!(lsp_archive_entry_escapes_target("/absolute/evil.exe"));
        assert!(lsp_archive_entry_escapes_target("C:\\absolute\\evil.exe"));
        assert!(lsp_archive_entry_escapes_target("C:/absolute/evil.exe"));
        assert!(lsp_archive_entry_escapes_target(""));
        assert!(lsp_archive_entry_escapes_target("   "));

        assert!(!lsp_archive_entry_escapes_target("gopls"));
        assert!(!lsp_archive_entry_escapes_target("./gopls"));
        assert!(!lsp_archive_entry_escapes_target("bin/gopls.exe"));
        assert!(!lsp_archive_entry_escapes_target("clangd/clangd"));
        assert!(!lsp_archive_entry_escapes_target("rust-analyzer"));
    }

    #[test]
    fn finalize_download_streams_bytes_and_renames_the_part_file_into_the_archive() {
        let runtime = Runtime::new().expect("test runtime");
        let sandbox = unique_bundle_sandbox("finalize-success");
        let bundle_dir = sandbox.join("go");
        fs::create_dir_all(&bundle_dir).unwrap();
        let bytes_downloaded = Arc::new(AtomicU64::new(0));
        let body = b"gopls archive body";
        let expected_checksum = format!("{:x}", Sha256::digest(body));

        let archive_path = runtime.block_on(async {
            let chunks =
                test_chunk_receiver(vec![Ok(body[..7].to_vec()), Ok(body[7..].to_vec())]).await;
            finalize_lsp_download(
                &bundle_dir,
                "lsp-gopls-windows-x64.zip",
                chunks,
                &expected_checksum,
                &bytes_downloaded,
            )
            .await
        });

        let archive_path = archive_path.expect("finalize should succeed");
        assert_eq!(archive_path, bundle_dir.join("lsp-gopls-windows-x64.zip"));
        assert_eq!(fs::read(&archive_path).unwrap(), body);
        assert!(!bundle_dir.join("download.part").exists());
        assert_eq!(bytes_downloaded.load(Ordering::Relaxed), body.len() as u64);

        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn finalize_download_rejects_a_checksum_mismatch_and_deletes_the_part_file() {
        let runtime = Runtime::new().expect("test runtime");
        let sandbox = unique_bundle_sandbox("finalize-checksum-fail");
        let bundle_dir = sandbox.join("clangd");
        fs::create_dir_all(&bundle_dir).unwrap();
        let bytes_downloaded = Arc::new(AtomicU64::new(0));

        let result = runtime.block_on(async {
            let chunks = test_chunk_receiver(vec![Ok(b"tampered archive".to_vec())]).await;
            finalize_lsp_download(
                &bundle_dir,
                "lsp-clangd-windows-x64.zip",
                chunks,
                &"0".repeat(64),
                &bytes_downloaded,
            )
            .await
        });

        assert!(matches!(result, Err(LspInstallFailure::Checksum { .. })));
        assert!(!bundle_dir.join("lsp-clangd-windows-x64.zip").exists());
        assert!(!bundle_dir.join("download.part").exists());

        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn finalize_download_fails_when_the_stream_ends_without_bytes() {
        let runtime = Runtime::new().expect("test runtime");
        let sandbox = unique_bundle_sandbox("finalize-empty");
        let bundle_dir = sandbox.join("marksman");
        fs::create_dir_all(&bundle_dir).unwrap();
        let bytes_downloaded = Arc::new(AtomicU64::new(0));

        let result = runtime.block_on(async {
            let chunks = test_chunk_receiver(Vec::new()).await;
            finalize_lsp_download(
                &bundle_dir,
                "lsp-marksman-windows-x64.zip",
                chunks,
                &"a".repeat(64),
                &bytes_downloaded,
            )
            .await
        });

        assert!(matches!(result, Err(LspInstallFailure::Download { .. })));
        assert!(!bundle_dir.join("download.part").exists());
        assert_eq!(bytes_downloaded.load(Ordering::Relaxed), 0);

        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn installed_marker_round_trips_and_reports_the_launch_name() {
        let sandbox = unique_bundle_sandbox("marker-round-trip");
        let bundle_dir = sandbox.join("lua");
        fs::create_dir_all(&bundle_dir).unwrap();

        assert!(read_installed_lsp_bundle(&bundle_dir).is_none());

        write_installed_lsp_bundle(
            &bundle_dir,
            &InstalledLspBundle {
                asset: "lsp-lua-language-server-windows-x64.zip".to_owned(),
                launch: "lua-language-server".to_owned(),
            },
        )
        .expect("marker write should succeed");

        assert_eq!(
            read_installed_lsp_bundle(&bundle_dir),
            Some(InstalledLspBundle {
                asset: "lsp-lua-language-server-windows-x64.zip".to_owned(),
                launch: "lua-language-server".to_owned(),
            })
        );
        assert!(
            lsp_bundle_binary_path(&bundle_dir, "lua-language-server")
                .to_string_lossy()
                .ends_with(if cfg!(windows) {
                    "lua-language-server.exe"
                } else {
                    "lua-language-server"
                })
        );

        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn command_override_prefers_an_installed_marker_only_for_repo_servers() {
        for id in ["go", "c", "cpp"] {
            let bundle_dir = lsp_bundle_dir(id);
            fs::create_dir_all(&bundle_dir).expect("bundle dir");
            let launch = registry_entry_for(id)
                .expect("entry")
                .bundle_launch()
                .to_owned();
            write_installed_lsp_bundle(
                &bundle_dir,
                &InstalledLspBundle {
                    asset: "lsp-sample-windows-x64.zip".to_owned(),
                    launch: launch.clone(),
                },
            )
            .expect("marker write");
            let binary = lsp_bundle_binary_path(&bundle_dir, &launch);
            fs::create_dir_all(binary.parent().unwrap()).unwrap();
            fs::write(binary, b"binary").unwrap();
        }

        let go = lsp_server_config("go", "gopls");
        let override_path = lsp_bundle_command_override(&go).expect("go override");
        assert!(override_path.starts_with(lsp_bundles_dir().join("go")));
        assert_eq!(
            resolved_lsp_server_command(&go),
            override_path.to_string_lossy()
        );

        let cpp = lsp_server_config("cpp", "clangd");
        let cpp_override = lsp_bundle_command_override(&cpp).expect("cpp override");
        assert!(cpp_override.starts_with(lsp_bundles_dir().join("cpp")));

        assert_eq!(
            resolved_lsp_server_command(&lsp_server_config("cpp", "clangd-custom")),
            "clangd-custom",
            "a customized command keeps the user's value"
        );

        write_installed_lsp_bundle(
            &lsp_bundle_dir("cpp"),
            &InstalledLspBundle {
                asset: "lsp-sample-windows-x64.zip".to_owned(),
                launch: "clangd".to_owned(),
            },
        )
        .expect("marker write");
        assert!(
            lsp_bundle_command_override(&cpp).is_none(),
            "bundles from before the current layout count as not installed"
        );

        let python = lsp_server_config("python", "pyright-langserver");
        assert!(
            lsp_bundle_command_override(&python).is_none(),
            "npm-only servers never resolve through the marker"
        );

        let rust = lsp_server_config("rust", "rust-analyzer");
        assert!(
            lsp_bundle_command_override(&rust).is_none(),
            "rust without an installed marker resolves through PATH"
        );

        let uninstalled_go = lsp_server_config("go", "gopls");
        let go_bundle_dir = lsp_bundle_dir("go");
        std::fs::remove_dir_all(go_bundle_dir).ok();
        assert!(
            lsp_bundle_command_override(&uninstalled_go).is_none(),
            "a missing marker falls back to PATH resolution"
        );

        for id in ["go", "c", "cpp"] {
            std::fs::remove_dir_all(lsp_bundle_dir(id)).ok();
        }
    }

    #[test]
    fn powershell_scripts_quote_each_path_exactly_once() {
        let archive = Path::new(r"C:\Users\O'Brien\lsps\go\lsp-gopls-windows-x64.zip");
        let target = Path::new(r"C:\Users\O'Brien\lsps\go");

        assert!(powershell_list_script(archive).ends_with(
            r"OpenRead('C:\Users\O''Brien\lsps\go\lsp-gopls-windows-x64.zip').Entries.FullName"
        ));
        assert!(powershell_extract_script(archive, target).ends_with(
            r"Expand-Archive -LiteralPath 'C:\Users\O''Brien\lsps\go\lsp-gopls-windows-x64.zip' -DestinationPath 'C:\Users\O''Brien\lsps\go' -Force"
        ));
    }

    #[test]
    fn archives_install_with_the_binary_in_a_subdirectory() {
        let sandbox = unique_bundle_sandbox("it's nested");
        let staged = sandbox.join("staged");
        let bundle_dir = sandbox.join("lua");
        fs::create_dir_all(staged.join("bin")).unwrap();
        fs::create_dir_all(&bundle_dir).unwrap();
        fs::write(staged.join("main.lua"), b"script").unwrap();
        fs::write(lsp_bundle_binary_path(&staged, "bin/server"), b"binary").unwrap();
        let archive = bundle_dir.join(if cfg!(windows) {
            "bundle.zip"
        } else {
            "bundle.tar.gz"
        });
        #[cfg(windows)]
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!(
                "Compress-Archive -Path (Join-Path {} '*') -DestinationPath {}",
                super::powershell_single_quoted(&staged),
                super::powershell_single_quoted(&archive)
            ))
            .status();
        #[cfg(not(windows))]
        let status = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&staged)
            .args(["bin", "main.lua"])
            .status();
        assert!(status.expect("archive tool should run").success());

        let binary = Runtime::new()
            .expect("test runtime")
            .block_on(super::activate_lsp_archive(
                &bundle_dir,
                &archive,
                "bin/server",
            ))
            .expect("archive should install");

        assert_eq!(binary, lsp_bundle_binary_path(&bundle_dir, "bin/server"));
        assert_eq!(fs::read(&binary).unwrap(), b"binary");
        assert_eq!(fs::read(bundle_dir.join("main.lua")).unwrap(), b"script");
        assert!(!archive.exists());
        assert!(read_installed_lsp_bundle(&bundle_dir).is_none());

        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn bundles_count_as_installed_only_after_verification() {
        let sandbox = unique_bundle_sandbox("finish");
        let bundle_dir = sandbox.join("lua");
        let install = RepoBundleInstall {
            id: "lua".to_owned(),
            asset: "lsp-lua-language-server-linux-x64.tar.gz".to_owned(),
            launch: "bin/lua-language-server".to_owned(),
        };

        reset_lsp_bundle_dir(&bundle_dir).unwrap();
        finish_lsp_bundle_install_in(&bundle_dir, &install, Ok(())).unwrap();
        assert_eq!(
            read_installed_lsp_bundle(&bundle_dir).map(|bundle| bundle.launch),
            Some("bin/lua-language-server".to_owned())
        );

        reset_lsp_bundle_dir(&bundle_dir).unwrap();
        assert!(
            read_installed_lsp_bundle(&bundle_dir).is_none(),
            "starting a new install clears the old marker"
        );

        let result = finish_lsp_bundle_install_in(
            &bundle_dir,
            &install,
            Err(LspInstallFailure::Verify {
                detail: "exited with 1".to_owned(),
            }),
        );
        assert!(matches!(result, Err(LspInstallFailure::Verify { .. })));
        assert!(!bundle_dir.exists());

        fs::remove_dir_all(sandbox).unwrap();
    }

    #[test]
    fn rust_install_decision_prefers_rustup_and_falls_back_to_the_repo() {
        assert_eq!(rust_install_decision(true), RustInstallDecision::Rustup);
        assert_eq!(
            rust_install_decision(false),
            RustInstallDecision::RepoDownload
        );
    }

    #[test]
    fn repo_bundle_installs_carry_the_id_asset_and_launch() {
        let install = RepoBundleInstall {
            id: "go".to_owned(),
            asset: "lsp-gopls-windows-x64.zip".to_owned(),
            launch: "gopls".to_owned(),
        };
        assert_eq!(install.id, "go");
        assert_eq!(install.asset, "lsp-gopls-windows-x64.zip");
        assert_eq!(install.launch, "gopls");
    }

    #[test]
    fn download_failures_stay_debuggable() {
        let failure = LspInstallFailure::MissingAsset {
            detail: "lsp-gopls-windows-x64.zip was not found".to_owned(),
        };
        assert!(format!("{failure:?}").contains("MissingAsset"));
        let failure = LspInstallFailure::Checksum {
            detail: "checksum mismatch for lsp-gopls-windows-x64.zip".to_owned(),
        };
        assert!(format!("{failure:?}").contains("checksum mismatch"));
    }
}

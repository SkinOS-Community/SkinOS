use crate::{
    daemon::{OperationAdapter, OperationContext, OperationFuture},
    model::{Event, Game, Request},
    session, settings,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, mpsc},
};
use zeroize::Zeroize;

#[derive(Default)]
pub struct MvpOperations {
    runtime: Arc<Mutex<()>>,
    apps: Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
    controls: RuntimeRegistry,
    destinations: DestinationRegistry,
    uninstall_plans: Arc<crate::uninstall::Confirmations>,
}

type DestinationRegistry = Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>;
struct DestinationOperation {
    path: PathBuf,
    registry: DestinationRegistry,
}
impl DestinationOperation {
    fn acquire(registry: DestinationRegistry, path: PathBuf) -> Result<Self> {
        let path = path.canonicalize().unwrap_or(path);
        ensure!(
            registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Destination lock unavailable"))?
                .insert(path.clone()),
            "Эта папка игры уже используется"
        );
        Ok(Self { path, registry })
    }
}
impl Drop for DestinationOperation {
    fn drop(&mut self) {
        if let Ok(mut registry) = self.registry.lock() {
            registry.remove(&self.path);
        }
    }
}

struct MvpDownloader {
    context: OperationContext,
    apps: Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
    destinations: DestinationRegistry,
}
impl MvpDownloader {
    fn destination(&self, appid: u32) -> Result<PathBuf> {
        let game = self
            .context
            .games
            .iter()
            .find(|game| game.appid == appid)
            .context("Игра отсутствует в библиотеке текущего аккаунта")?;
        skinos_downloader::library::installation_directory(
            &settings::load()?.steamapps_dir,
            appid,
            game.installdir.as_deref().unwrap_or(&appid.to_string()),
        )
    }
}
impl crate::download_queue::DownloadExecutor for MvpDownloader {
    fn validate(
        &self,
        job: &crate::download_queue::DownloadJob,
    ) -> Result<skinos_downloader::InstallPlatform> {
        ensure!(
            job.steamid == self.context.steamid,
            "Download account changed"
        );
        let mut game = self
            .context
            .games
            .iter()
            .find(|game| game.appid == job.appid)
            .cloned()
            .context("Игра отсутствует в библиотеке текущего аккаунта")?;
        annotate_installed(std::slice::from_mut(&mut game));
        if job.is_update {
            ensure!(game.installed_dir.is_some(), "Сначала установите игру");
        }
        let platform = download_platform(&game, job.platform, job.is_update)?;
        self.destination(job.appid)?;
        Ok(platform)
    }
    fn can_start(&self, job: &crate::download_queue::DownloadJob) -> bool {
        if self
            .apps
            .lock()
            .map_or(true, |apps| apps.contains(&job.appid))
        {
            return false;
        }
        let Ok(path) = self.destination(job.appid) else {
            return true;
        };
        let path = path.canonicalize().unwrap_or(path);
        self.destinations
            .lock()
            .is_ok_and(|paths| !paths.contains(&path))
    }
    fn resource_key(&self, job: &crate::download_queue::DownloadJob) -> Result<String> {
        let path = self.destination(job.appid)?;
        Ok(path
            .canonicalize()
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned())
    }
    fn cleanup_completed(
        &self,
        job: crate::download_queue::DownloadJob,
        events: mpsc::UnboundedSender<Event>,
    ) -> crate::download_queue::DownloadFuture {
        let account = self.context.steamid.clone();
        let apps = self.apps.clone();
        let destinations = self.destinations.clone();
        Box::pin(async move {
            ensure!(job.steamid == account, "Download account changed");
            let appid = job.appid;
            let outcome = tokio::task::spawn_blocking(
                move || -> Result<Option<skinos_downloader::CacheCleanup>> {
                    if !apps
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Operation lock unavailable"))?
                        .insert(appid)
                    {
                        return Ok(None);
                    }
                    let _app = AppOperation { appid, apps };
                    let config = settings::load()?;
                    let installed =
                        skinos_downloader::library::read_appmanifest(&config.steamapps_dir, appid)?;
                    let _destination =
                        DestinationOperation::acquire(destinations, installed.install_dir)?;
                    if !crate::download_queue::completed_cache_cleanup_allowed(
                        &session::data_dir()?,
                        appid,
                    )? {
                        return Ok(None);
                    }
                    skinos_downloader::cleanup_completed_download_cache(
                        &config.steamapps_dir,
                        appid,
                    )
                    .map(Some)
                },
            )
            .await??;
            let payload = match outcome {
                Some(outcome) => serde_json::to_value(outcome)?,
                None => {
                    json!({"appid":appid,"skipped":true,"removed_directories":0,"removed_bytes":0})
                }
            };
            let _ = events.send(Event::new(
                job.request_id.as_deref(),
                "download_cache_cleaned",
                payload,
            ));
            Ok(())
        })
    }
    fn run(
        &self,
        job: crate::download_queue::DownloadJob,
        control: skinos_downloader::InstallControl,
        events: mpsc::UnboundedSender<Event>,
    ) -> crate::download_queue::DownloadFuture {
        let mut context = self.context.clone();
        let apps = self.apps.clone();
        let destinations = self.destinations.clone();
        Box::pin(async move {
            ensure!(job.steamid == context.steamid, "Download account changed");
            control.checkpoint()?;
            {
                let mut active = apps
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Operation lock unavailable"))?;
                ensure!(
                    active.insert(job.appid),
                    "Эта игра уже запущена или обновляется"
                );
            }
            let _app = AppOperation {
                appid: job.appid,
                apps,
            };
            annotate_installed(&mut context.games);
            let game = context
                .games
                .iter()
                .find(|game| game.appid == job.appid)
                .context("Игра отсутствует в библиотеке текущего аккаунта")?
                .clone();
            if job.is_update {
                ensure!(game.installed_dir.is_some(), "Сначала установите игру");
            }
            let config = settings::load()?;
            let platform = job
                .platform
                .context("Выберите версию игры перед загрузкой")?;
            ensure!(
                download_platform(&game, Some(platform), job.is_update)? == platform,
                "Версия установленной игры изменилась; обновите очередь"
            );
            let destination = skinos_downloader::library::installation_directory(
                &config.steamapps_dir,
                job.appid,
                game.installdir.as_deref().unwrap_or(&job.appid.to_string()),
            )?;
            let _destination = DestinationOperation::acquire(destinations, destination.clone())?;
            let id = job.request_id.clone();
            let sink = events.clone();
            let progress = Arc::new(move |progress: skinos_downloader::InstallProgress| {
                let _ = sink.send(Event::new(
                    id.as_deref(),
                    "install_progress",
                    serde_json::to_value(progress).unwrap_or_default(),
                ));
            });
            let record = skinos_downloader::install(
                context.connection,
                skinos_downloader::InstallRequest {
                    appid: job.appid,
                    steamid: context.steamid.clone(),
                    destination,
                    platform,
                    steamapps_dir: Some(config.steamapps_dir),
                    download_region_id: config.download_region_id,
                },
                progress,
                control,
            )
            .await?;
            let _=events.send(Event::new(job.request_id.as_deref(),"install_complete",json!({"appid":job.appid,"install_dir":record.install_dir,"build_id":record.build_id,"platform":record.platform})));
            if let Some(game) = context
                .games
                .iter_mut()
                .find(|game| game.appid == job.appid)
            {
                game.available_build_id = Some(record.build_id);
            }
            annotate_installed(&mut context.games);
            let _ = session::cache_library(&context.steamid, &context.games);
            let _ = events.send(Event::new(
                job.request_id.as_deref(),
                "library",
                json!({"steamid":context.steamid,"games":context.games,"cached":false}),
            ));
            Ok(())
        })
    }
}

type RuntimeRegistry =
    Arc<std::sync::Mutex<std::collections::HashMap<u32, mpsc::UnboundedSender<RuntimeControl>>>>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloudConflictChoice {
    Cloud,
    Local,
    Cancel,
}
impl CloudConflictChoice {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "cloud" => Ok(Self::Cloud),
            "local" => Ok(Self::Local),
            "cancel" => Ok(Self::Cancel),
            _ => bail!("Unsupported Steam Cloud conflict choice"),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Cloud => "cloud",
            Self::Local => "local",
            Self::Cancel => "cancel",
        }
    }
}
#[derive(Clone, Copy)]
enum RuntimeControl {
    Stop,
    Presence(u32),
    ResolveCloudConflict(CloudConflictChoice),
}
struct RuntimeSession {
    events: mpsc::UnboundedSender<Event>,
    controls: RuntimeRegistry,
}
struct RuntimeRegistration {
    appid: u32,
    controls: RuntimeRegistry,
}
impl Drop for RuntimeRegistration {
    fn drop(&mut self) {
        if let Ok(mut registry) = self.controls.lock() {
            registry.remove(&self.appid);
        }
    }
}

fn enqueue_control(controls: &RuntimeRegistry, appid: u32, control: RuntimeControl) -> Result<()> {
    let channel = controls
        .lock()
        .map_err(|_| anyhow::anyhow!("Runtime control unavailable"))?
        .get(&appid)
        .cloned()
        .context("This game has already exited")?;
    channel
        .send(control)
        .context("Game runtime has already exited")
}

fn enqueue_stop(controls: &RuntimeRegistry, appid: u32) -> Result<()> {
    enqueue_control(controls, appid, RuntimeControl::Stop)
}

fn enqueue_cloud_conflict_resolution(
    controls: &RuntimeRegistry,
    appid: u32,
    choice: CloudConflictChoice,
) -> Result<()> {
    enqueue_control(
        controls,
        appid,
        RuntimeControl::ResolveCloudConflict(choice),
    )
}

fn steam_cloud_enabled(global_enabled: bool, game_enabled: bool, input_diagnostic: bool) -> bool {
    global_enabled && game_enabled && !input_diagnostic
}

struct AppOperation {
    appid: u32,
    apps: Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
}
impl Drop for AppOperation {
    fn drop(&mut self) {
        if let Ok(mut apps) = self.apps.lock() {
            apps.remove(&self.appid);
        }
    }
}

pub fn installation_directory(appid: u32) -> Result<PathBuf> {
    let root = settings::load()?.steamapps_dir;
    Ok(skinos_downloader::library::read_appmanifest(&root, appid)?.install_dir)
}

fn installed(game: &Game) -> Option<skinos_downloader::InstalledGame> {
    settings::load()
        .ok()
        .and_then(|s| {
            skinos_downloader::library::read_appmanifest(&s.steamapps_dir, game.appid).ok()
        })
        .or_else(|| {
            session::data_dir().ok().and_then(|r| {
                skinos_downloader::read_install(&r.join("games").join(game.appid.to_string())).ok()
            })
        })
}

fn is_windows(entry: &crate::model::LaunchEntry) -> bool {
    entry
        .oslist
        .as_deref()
        .is_none_or(|v| v.is_empty() || v.split(',').any(|os| os.trim() == "windows"))
}
fn is_macos(entry: &crate::model::LaunchEntry) -> bool {
    entry
        .oslist
        .as_deref()
        .is_some_and(|v| v.split(',').any(|os| os.trim() == "macos"))
        && entry.osarch.as_deref() != Some("32")
}
fn is_default_public(entry: &crate::model::LaunchEntry) -> bool {
    entry
        .launch_type
        .as_deref()
        .is_none_or(|v| v.is_empty() || v == "default")
        && entry.betakey.as_deref().is_none_or(str::is_empty)
}
fn is_macho_file(path: &Path) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 4];
    if !std::fs::File::open(path).is_ok_and(|mut file| file.read_exact(&mut magic).is_ok()) {
        return false;
    }
    matches!(
        u32::from_be_bytes(magic),
        0xfeedface
            | 0xcefaedfe
            | 0xfeedfacf
            | 0xcffaedfe
            | 0xcafebabe
            | 0xbebafeca
            | 0xcafebabf
            | 0xbfbafeca
    )
}

fn installed_platform(game: &Game, dir: &Path) -> Option<String> {
    // Common depots may include macOS wrapper scripts in a Windows install.
    // Prefer actual native app/binary evidence, then a Windows executable, and
    // use a wrapper only when neither platform has a more specific artifact.
    game.launch
        .iter()
        .filter(|e| is_default_public(e))
        .filter_map(|e| {
            let path = relative_game_path(dir, &e.executable).ok()?;
            if is_macos(e) && path.extension().is_some_and(|v| v == "app") && path.is_dir() {
                Some((3, "macos"))
            } else if !path.is_file() {
                None
            } else if is_macos(e) && is_macho_file(&path) {
                Some((3, "macos"))
            } else if is_windows(e)
                && path
                    .extension()
                    .is_some_and(|v| v.eq_ignore_ascii_case("exe"))
            {
                Some((2, "windows"))
            } else if is_macos(e) {
                Some((1, "macos"))
            } else {
                None
            }
        })
        .max_by_key(|(specificity, _)| *specificity)
        .map(|(_, platform)| platform.to_owned())
}

fn launch_entry<'a>(
    game: &'a Game,
    dir: &Path,
    windows: bool,
) -> Result<&'a crate::model::LaunchEntry> {
    ensure!(
        windows || game.launch_metadata_known,
        "Данные запуска и сохранений игры устарели. Обновите библиотеку перед запуском macOS-версии"
    );
    game.launch
        .iter()
        .filter(|e| is_default_public(e))
        .filter(|e| if windows { is_windows(e) } else { is_macos(e) })
        .filter(|e| {
            relative_game_path(dir, &e.executable).is_ok_and(|p| {
                if windows {
                    p.is_file()
                } else {
                    p.is_file() || p.extension().is_some_and(|v| v == "app") && p.is_dir()
                }
            })
        })
        // PICS option numbers are stable identifiers, not array positions.
        // Old library caches omit them; retain their existing order until refresh.
        .min_by_key(|entry| (entry.id.is_none(), entry.id.unwrap_or_default()))
        .with_context(|| {
            if windows {
                "Не найдены установленные Windows-файлы. Установите Windows-версию через NotProton"
            } else {
                "Не найдены установленные macOS-файлы игры"
            }
        })
}

fn game_with_fresh_launch_metadata(
    game: &Game,
    metadata: steam_cm_protocol::pics::AppCatalogInfo,
) -> Result<Game> {
    ensure!(
        metadata.appid == game.appid,
        "Steam returned launch metadata for another game"
    );
    ensure!(
        !metadata.name.trim().is_empty(),
        "Steam returned launch metadata without a game identity"
    );
    let mut refreshed = game.clone();
    refreshed.name = metadata.name;
    refreshed.installdir = metadata.installdir;
    refreshed.launch = metadata
        .launch
        .into_iter()
        .map(crate::model::LaunchEntry::from)
        .collect();
    refreshed.cloud_config = metadata.cloud_config;
    refreshed.launch_metadata_known = true;
    Ok(refreshed)
}

async fn game_for_launch<'a>(
    game: &'a Game,
    windows: bool,
    metadata: impl std::future::Future<Output = Result<steam_cm_protocol::pics::AppCatalogInfo>>,
) -> Result<std::borrow::Cow<'a, Game>> {
    if windows {
        return Ok(std::borrow::Cow::Borrowed(game));
    }
    // `known` distinguishes legacy caches from an explicitly empty UFS object;
    // it does not prove that launch options or save paths survived a game update.
    // Native launch already requires a live connection, so resolve its current
    // PICS metadata each time before selecting an executable or save policy.
    let metadata = metadata.await.context(
        "Не удалось обновить данные запуска и сохранений. Обновите библиотеку и повторите запуск",
    )?;
    game_with_fresh_launch_metadata(game, metadata).map(std::borrow::Cow::Owned)
}

fn launch_arguments(
    entry: &crate::model::LaunchEntry,
    options: &skinos_compat::GameSettings,
    windows: bool,
) -> Result<Vec<String>> {
    let mut arguments = skinos_compat::parse_arguments(entry.arguments.as_deref().unwrap_or(""))
        .map_err(anyhow::Error::msg)?;
    // NotProton appends its custom arguments when constructing the runner plan.
    if !windows {
        arguments.extend(
            skinos_compat::parse_arguments(&options.launch_arguments)
                .map_err(anyhow::Error::msg)?,
        );
    }
    Ok(arguments)
}

pub fn annotate_installed(games: &mut [Game]) {
    for game in games {
        game.windows_supported = game
            .launch
            .iter()
            .filter(|e| is_default_public(e))
            .any(is_windows);
        game.macos_supported = game
            .launch
            .iter()
            .filter(|e| is_default_public(e))
            .any(is_macos);
        game.linux_supported = game
            .launch
            .iter()
            .filter(|e| is_default_public(e))
            .any(|e| {
                e.oslist
                    .as_deref()
                    .is_some_and(|v| v.split(',').any(|os| os.trim() == "linux"))
            });
        let record = installed(game);
        game.installed_dir = record
            .as_ref()
            .map(|r| r.install_dir.to_string_lossy().into_owned());
        game.installed_build_id = record.as_ref().map(|r| r.build_id.clone());
        game.installed_platform = record.as_ref().and_then(|r| {
            r.platform
                .map(|p| p.os().to_owned())
                .or_else(|| installed_platform(game, &r.install_dir))
        });
        game.update_available = game
            .available_build_id
            .as_ref()
            .zip(game.installed_build_id.as_ref())
            .is_some_and(|(a, b)| a != b);
    }
}

/// The download version is an installation choice, independent of launcher
/// preferences. An installed variant cannot be converted by an update or retry.
fn download_platform(
    game: &Game,
    requested: Option<skinos_downloader::InstallPlatform>,
    is_update: bool,
) -> Result<skinos_downloader::InstallPlatform> {
    use skinos_downloader::InstallPlatform;
    let installed = match game.installed_platform.as_deref() {
        Some("macos") => Some(InstallPlatform::Macos),
        Some("windows") => Some(InstallPlatform::Windows),
        Some(_) => bail!("Неизвестная версия установленной игры"),
        None => None,
    };
    let selected = if game.installed_dir.is_some() || is_update {
        let installed = installed.context(
            "Не удалось определить версию установленной игры. Обновите библиотеку перед загрузкой",
        )?;
        ensure!(
            requested.is_none_or(|requested| requested == installed),
            "Установлена другая версия игры. Сначала удалите её с устройства"
        );
        installed
    } else {
        requested.unwrap_or(if game.macos_supported {
            InstallPlatform::Macos
        } else {
            InstallPlatform::Windows
        })
    };
    ensure!(
        match selected {
            InstallPlatform::Macos => game.macos_supported,
            InstallPlatform::Windows => game.windows_supported,
        },
        "У игры нет версии для выбранной платформы"
    );
    Ok(selected)
}

fn platform(
    game: &Game,
    settings: &skinos_compat::GameSettings,
) -> Result<skinos_downloader::InstallPlatform> {
    use skinos_downloader::InstallPlatform;
    // There is one installed variant per app. A stale launch preference must
    // never reinterpret native files as Windows content (or vice versa).
    match game.installed_platform.as_deref() {
        Some("macos") => return Ok(InstallPlatform::Macos),
        Some("windows") => return Ok(InstallPlatform::Windows),
        Some(_) => bail!("Неизвестная версия установленной игры"),
        None => {}
    }
    match settings.compatibility.as_str() {
        "notproton" => {
            ensure!(game.windows_supported, "У игры нет Windows-варианта");
            Ok(InstallPlatform::Windows)
        }
        "native" => {
            ensure!(game.macos_supported, "У игры нет macOS-варианта");
            Ok(InstallPlatform::Macos)
        }
        "auto" if !game.macos_supported => {
            ensure!(game.windows_supported, "Нет совместимого варианта запуска");
            Ok(InstallPlatform::Windows)
        }
        "auto" => Ok(InstallPlatform::Macos),
        _ => bail!("Неизвестный способ запуска"),
    }
}

impl OperationAdapter for MvpOperations {
    fn download_executor(
        &self,
        context: OperationContext,
    ) -> Option<Arc<dyn crate::download_queue::DownloadExecutor>> {
        Some(Arc::new(MvpDownloader {
            context,
            apps: self.apps.clone(),
            destinations: self.destinations.clone(),
        }))
    }
    fn set_presence(&self, state: u32) {
        if let Ok(controls) = self.controls.lock() {
            for channel in controls.values() {
                let _ = channel.send(RuntimeControl::Presence(state));
            }
        }
    }
    fn run(
        &self,
        request: Request,
        mut context: OperationContext,
        events: mpsc::UnboundedSender<Event>,
    ) -> OperationFuture {
        let destinations = self.destinations.clone();
        let runtime_lock = self.runtime.clone();
        let apps = self.apps.clone();
        let controls = self.controls.clone();
        let uninstall_plans = self.uninstall_plans.clone();
        Box::pin(async move {
            annotate_installed(&mut context.games);
            if request.command == "check_updates" {
                let only = request.payload.get("appid").and_then(|v| v.as_u64());
                let mut updates = vec![];
                for game in context.games.iter().filter(|g| {
                    g.installed_dir.is_some() && only.is_none_or(|id| id == u64::from(g.appid))
                }) {
                    let installed = installed(game).context("Установленная игра недоступна")?;
                    let build = skinos_downloader::latest_build(
                        &context.connection,
                        game.appid,
                        download_platform(game, None, true)?,
                    )
                    .await?;
                    updates.push(json!({"appid":game.appid,"installed_build_id":installed.build_id,"available_build_id":build,"update_available":installed.build_id!=build}));
                    let _ = events.send(Event::new(
                        Some(&request.id),
                        "updates",
                        json!({"games":updates,"complete":false}),
                    ));
                }
                let _ = events.send(Event::new(
                    Some(&request.id),
                    "updates",
                    json!({"games":updates,"complete":true}),
                ));
                return Ok(());
            }
            let appid = request
                .payload
                .get("appid")
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0)
                .context("Missing valid AppID")?;
            if request.command == "stop_game" {
                enqueue_stop(&controls, appid)?;
                let _ = events.send(Event::new(
                    Some(&request.id),
                    "stop_requested",
                    json!({"appid":appid}),
                ));
                return Ok(());
            }
            if request.command == "resolve_cloud_conflict" {
                let raw = request
                    .payload
                    .get("choice")
                    .and_then(|v| v.as_str())
                    .context("Missing Steam Cloud conflict choice")?;
                let choice = CloudConflictChoice::parse(raw)?;
                enqueue_cloud_conflict_resolution(&controls, appid, choice)?;
                let _ = events.send(Event::new(
                    Some(&request.id),
                    "cloud_conflict_resolved",
                    json!({"appid":appid,"choice":choice.as_str()}),
                ));
                return Ok(());
            }
            {
                let mut active = apps
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Operation lock unavailable"))?;
                ensure!(
                    active.insert(appid),
                    "Эта игра уже запущена или обновляется"
                );
            }
            let _app = AppOperation { appid, apps };
            let game = context
                .games
                .iter()
                .find(|g| g.appid == appid)
                .context("Игра отсутствует в библиотеке текущего аккаунта")?
                .clone();
            if matches!(
                request.command.as_str(),
                "get_uninstall_plan" | "uninstall_game"
            ) {
                let config = settings::load()?;
                let library = config.steamapps_dir.clone();
                let record = installed(&game).context("Игра уже удалена с устройства")?;
                let _destination = DestinationOperation::acquire(destinations, record.install_dir)?;
                if request.command == "get_uninstall_plan" {
                    let legacy = session::data_dir()?.join("games");
                    let root = library.clone();
                    let plan = tokio::task::spawn_blocking(move || {
                        skinos_downloader::library::uninstall_plan(&root, appid, Some(&legacy))
                    })
                    .await??;
                    let payload = uninstall_plans.insert(&context.steamid, &library, plan)?;
                    let _ = events.send(Event::new(Some(&request.id), "uninstall_plan", payload));
                    return Ok(());
                }
                let token = request.payload["confirmation_token"]
                    .as_str()
                    .context("Сначала подтвердите удаление игры в приложении")?;
                let plan = uninstall_plans.take(token, &context.steamid, appid, &library)?;
                if let Some(downloads) = &context.downloads {
                    downloads.remove_if_idle(appid).await?;
                }
                // The blocking transaction owns both guards. Logout/quit may
                // drop this future, but cannot release the paths while deletion
                // is still in progress on the blocking pool.
                let result = tokio::task::spawn_blocking(move || {
                    let (_app, _destination) = (_app, _destination);
                    skinos_downloader::library::uninstall(&plan)
                })
                .await?;
                if let Ok(outcome) = &result {
                    let _ = events.send(Event::new(
                        Some(&request.id),
                        "game_uninstalled",
                        serde_json::to_value(outcome)?,
                    ));
                }
                // A disk error can leave a tombstone after detaching the
                // manifest. Refresh facts even on failure, without claiming
                // successful deletion or leaving stale installed state.
                annotate_installed(&mut context.games);
                let _ = session::cache_library(&context.steamid, &context.games);
                let _ = events.send(Event::new(
                    Some(&request.id),
                    "library",
                    json!({"steamid":context.steamid,"games":context.games,"cached":false}),
                ));
                return result.map(|_| ());
            }
            let options = settings::game(appid)?;
            let platform = platform(&game, &options)?;
            match request.command.as_str() {
                "launch_game" | "diagnose_input" => {
                    let _exclusive = runtime_lock
                        .try_lock_owned()
                        .context("Сначала закройте текущую игру")?;
                    let record = installed(&game).context("Сначала установите игру")?;
                    let _destination =
                        DestinationOperation::acquire(destinations, record.install_dir.clone())?;
                    let result = launch(
                        &request,
                        &context,
                        &game,
                        &record,
                        platform,
                        &options,
                        RuntimeSession { events, controls },
                    )
                    .await;
                    if let Err(error) = &result {
                        let _ =
                            crate::diagnostics::record_launch_error(appid, &format!("{error:#}"));
                    }
                    result
                }
                _ => bail!("Unknown game operation"),
            }
        })
    }
}

fn relative_game_path(root: &Path, value: &str) -> Result<PathBuf> {
    let normalized = value.replace('\\', "/");
    let path = Path::new(&normalized);
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
        "Invalid game launch path"
    );
    let result = root
        .join(path)
        .canonicalize()
        .context("Game launch path is missing")?;
    ensure!(
        result.starts_with(root.canonicalize()?),
        "Game launch path escapes installation"
    );
    Ok(result)
}

fn host_binary() -> Result<PathBuf> {
    let own = std::env::current_exe()?;
    let host = own
        .parent()
        .context("Backend executable parent missing")?
        .join("skinos-runtime-host");
    ensure!(
        host.is_file(),
        "Модуль запуска ещё не включён в эту сборку приложения"
    );
    Ok(host)
}

async fn launch(
    request: &Request,
    context: &OperationContext,
    game: &Game,
    record: &skinos_downloader::InstalledGame,
    platform: skinos_downloader::InstallPlatform,
    options: &skinos_compat::GameSettings,
    runtime: RuntimeSession,
) -> Result<()> {
    let RuntimeSession { events, controls } = runtime;
    crate::diagnostics::clear_launch_error(game.appid)?;
    let (control_tx, mut control_rx) = mpsc::unbounded_channel();
    controls
        .lock()
        .map_err(|_| anyhow::anyhow!("Runtime control unavailable"))?
        .insert(game.appid, control_tx);
    let _registration = RuntimeRegistration {
        appid: game.appid,
        controls,
    };
    let destination = &record.install_dir;
    let windows = platform == skinos_downloader::InstallPlatform::Windows;
    let input_diagnostic = request.command == "diagnose_input";
    ensure!(
        !input_diagnostic || windows,
        "Для этой проверки выберите установленную Windows-игру через NotProton"
    );
    ensure!(
        record.appid == game.appid,
        "Installed game identity mismatch"
    );
    let game = game_for_launch(
        game,
        windows,
        skinos_downloader::application_metadata(&context.connection, game.appid),
    )
    .await?;
    let game = game.as_ref();
    let entry = launch_entry(game, destination, windows)?;
    let executable = relative_game_path(destination, &entry.executable)?;
    let working_dir = match entry.workingdir.as_deref().filter(|v| !v.is_empty()) {
        Some(value) => relative_game_path(destination, value)?,
        None => destination.canonicalize()?,
    };
    let arguments = launch_arguments(entry, options, windows)?;
    let config = settings::load()?;
    let compatibility = if windows {
        let prepare = skinos_compat::PrepareRequest {
            home: PathBuf::from(std::env::var_os("HOME").context("User home unavailable")?),
            data_dir: session::data_dir()?,
            steamapps_dir: config.steamapps_dir.clone(),
            crossover_path: config.crossover_path.clone(),
            appid: game.appid,
            install_dir: destination.clone(),
            executable: executable.clone(),
            arguments: arguments.clone(),
            working_dir: working_dir.clone(),
            settings: options.clone(),
        };
        Some(
            tokio::task::spawn_blocking(move || skinos_compat::prepare_launch(&prepare))
                .await?
                .map_err(anyhow::Error::msg)?,
        )
    } else {
        None
    };
    let mut initial_persona = context.persona_state;
    while let Ok(control) = control_rx.try_recv() {
        match control {
            RuntimeControl::Presence(state) => initial_persona = state,
            RuntimeControl::ResolveCloudConflict(_) => {}
            RuntimeControl::Stop => {
                let _ = events.send(Event::new(
                    Some(&request.id),
                    "launch_status",
                    json!({"appid":game.appid,"state":"exited","steamid":context.steamid}),
                ));
                return Ok(());
            }
        }
    }
    let account = session::list_accounts()?
        .into_iter()
        .find(|a| a.steamid == context.steamid)
        .context("Saved account is missing")?;
    let token = session::load_refresh_token(&context.steamid)?;
    let mut command = tokio::process::Command::new(host_binary()?);
    command
        .arg("run")
        .arg("--state-root")
        .arg(session::data_dir()?.join("runtime"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("Cannot start SkinOs runtime host")?;
    let mut stderr = child.stderr.take().context("Missing runtime diagnostics")?;
    let stderr_task = tokio::spawn(async move {
        let mut tail = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stderr.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&chunk[..n]);
            if tail.len() > 32768 {
                tail.drain(..tail.len() - 32768);
            }
        }
        Ok::<_, std::io::Error>(String::from_utf8_lossy(&tail).into_owned())
    });
    let mut input = child.stdin.take().context("Missing runtime input")?;
    let output = child.stdout.take().context("Missing runtime events")?;
    let mut launch = json!({"protocol_version":1,"command":"launch","appid":game.appid,"steamid":context.steamid,
        "account_name":account.account_name,"refresh_token":token.expose_secret(),"install_dir":destination,
        "executable":executable,"arguments":arguments,"working_dir":working_dir,
        "launch_option_id":entry.id,"cloud_config":game.cloud_config,
        "name":game.name,"build_id":record.build_id,"depots":record.depots,"compatibility":compatibility,"persona_state":initial_persona});
    launch["input_diagnostic"] = json!(input_diagnostic);
    // A requested diagnostic temporarily enables the same input path without
    // changing the user's saved per-game preference.
    launch["steam_input"] = json!(windows && (options.steam_input || input_diagnostic));
    launch["steam_cloud"] = json!(steam_cloud_enabled(
        config.steam_cloud,
        options.steam_cloud,
        input_diagnostic
    ));
    let mut bytes = serde_json::to_vec(&launch)?;
    if let serde_json::Value::String(mut secret) = launch["refresh_token"].take() {
        secret.zeroize();
    }
    bytes.push(b'\n');
    let written = input.write_all(&bytes).await;
    bytes.zeroize();
    if let Err(error) = written {
        drop(input);
        let _ = child.wait().await;
        let detail = stderr_task
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        if !detail.trim().is_empty() {
            bail!("{}", crate::diagnostics::redact(&detail));
        }
        return Err(error.into());
    }
    let mut lines = BufReader::new(output).lines();
    let mut seen_running = false;
    let mut cancelled_before_launch = false;
    let mut seen_input_diagnostic = false;
    let mut host_error = false;
    let mut failure_message = None;
    loop {
        let line = tokio::select! {
            line=lines.next_line()=>line?,
            control=control_rx.recv()=>{
                if let Some(control)=control {
                    if matches!(control, RuntimeControl::Stop | RuntimeControl::ResolveCloudConflict(CloudConflictChoice::Cancel)) && !seen_running {
                        cancelled_before_launch = true;
                    }
                    let value=match control {
                        RuntimeControl::Stop=>json!({"command":"stop","appid":game.appid}),
                        RuntimeControl::Presence(state)=>json!({"command":"set_presence","appid":game.appid,"state":state}),
                        RuntimeControl::ResolveCloudConflict(choice)=>json!({"command":"resolve_cloud_conflict","appid":game.appid,"choice":choice.as_str()}),
                    };
                    let mut bytes=serde_json::to_vec(&value)?;bytes.push(b'\n');
                    input.write_all(&bytes).await.context("Game control pipe closed")?;
                    input.flush().await?;
                }
                continue;
            }
        };
        let Some(line) = line else { break };
        ensure!(line.len() <= 1_048_576, "Runtime event exceeds size limit");
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(kind) = event.get("event").and_then(|v| v.as_str()) else {
            continue;
        };
        let payload = event.get("payload").cloned().unwrap_or_default();
        match kind {
            "launch_status" => {
                ensure!(
                    payload.get("appid").and_then(|v| v.as_u64()) == Some(game.appid as u64),
                    "Runtime returned a different game identity"
                );
                if payload.get("state").and_then(|v| v.as_str()) == Some("running") {
                    ensure!(
                        payload.get("steamid").and_then(|v| v.as_str())
                            == Some(context.steamid.as_str()),
                        "Runtime did not confirm the expected Steam account"
                    );
                    seen_running = true;
                }
                if payload.get("state").and_then(|v| v.as_str()) == Some("failed") {
                    host_error = true;
                    failure_message = payload
                        .get("message")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                }
                let kind = if input_diagnostic {
                    "steam_input_status"
                } else {
                    kind
                };
                let _ = events.send(Event::new(Some(&request.id), kind, payload));
            }
            "cloud_conflict" => {
                ensure!(
                    payload.get("appid").and_then(|v| v.as_u64()) == Some(game.appid as u64),
                    "Steam Cloud conflict belongs to another game"
                );
                let _ = events.send(Event::new(Some(&request.id), kind, payload));
            }
            "steam_input_diagnostics" if input_diagnostic => {
                ensure!(
                    payload["appid"].as_u64() == Some(u64::from(game.appid))
                        && payload["steamid"].as_str() == Some(context.steamid.as_str()),
                    "Steam Input diagnostic identity mismatch"
                );
                seen_input_diagnostic = payload["summary"]["api_initialized"] == true
                    && payload["summary"]["identity_verified"] == true
                    && payload["summary"]["appid_verified"] == true
                    && payload["summary"]["appid"].as_u64() == Some(u64::from(game.appid))
                    && payload["summary"]["scan_completed"] == true;
                let _ = events.send(Event::new(Some(&request.id), kind, payload));
            }
            "steam_input_status" | "steam_input_rumble_status" if !input_diagnostic => {
                ensure!(
                    payload["appid"].as_u64() == Some(u64::from(game.appid)),
                    "Steam Input status belongs to another game"
                );
                // A controller transport error must not turn a running game
                // into a launch failure. Bind the status to this launch owner.
                let mut payload = payload;
                payload["steamid"] = json!(context.steamid);
                let _ = events.send(Event::new(Some(&request.id), kind, payload));
            }
            "error" => {
                host_error = true;
                failure_message = payload
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
            }
            _ => {}
        }
    }
    drop(input);
    let status = child.wait().await?;
    let stderr = stderr_task
        .await
        .context("Runtime diagnostics reader failed")??;
    if let Some(message) = failure_message {
        bail!("{}", crate::diagnostics::redact(&message));
    }
    if !status.success() && !stderr.trim().is_empty() {
        bail!("{}", crate::diagnostics::redact(&stderr));
    }
    ensure!(
        status.success(),
        "Игровой движок завершился с ошибкой ({status}). Подробности — в журнале запуска"
    );
    ensure!(
        if input_diagnostic {
            seen_input_diagnostic
        } else {
            seen_running || cancelled_before_launch
        },
        "Игровой движок завершился до подтверждения запуска. Откройте журнал запуска"
    );
    ensure!(
        !host_error,
        "Игровой движок сообщил об ошибке. Откройте журнал запуска"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stop_only_reaches_the_registered_game_and_ended_channels_fail() {
        let registry: RuntimeRegistry = Arc::default();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        registry.lock().unwrap().insert(42, sender);
        assert!(enqueue_stop(&registry, 43).is_err());
        assert!(receiver.try_recv().is_err());
        enqueue_stop(&registry, 42).unwrap();
        assert!(matches!(receiver.try_recv().unwrap(), RuntimeControl::Stop));
        drop(receiver);
        assert!(enqueue_stop(&registry, 42).is_err());
    }
    #[test]
    fn cloud_conflict_choice_and_enabled_flags_enforce_policy() {
        assert_eq!(
            CloudConflictChoice::parse("cloud").unwrap(),
            CloudConflictChoice::Cloud
        );
        assert_eq!(
            CloudConflictChoice::parse("local").unwrap(),
            CloudConflictChoice::Local
        );
        assert_eq!(
            CloudConflictChoice::parse("cancel").unwrap(),
            CloudConflictChoice::Cancel
        );
        assert!(CloudConflictChoice::parse("other").is_err());
        assert!(steam_cloud_enabled(true, true, false));
        assert!(!steam_cloud_enabled(false, true, false));
        assert!(!steam_cloud_enabled(true, false, false));
        assert!(!steam_cloud_enabled(true, true, true));

        let registry: RuntimeRegistry = Arc::default();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        registry.lock().unwrap().insert(42, sender);
        assert!(
            enqueue_cloud_conflict_resolution(&registry, 43, CloudConflictChoice::Cloud).is_err()
        );
        enqueue_cloud_conflict_resolution(&registry, 42, CloudConflictChoice::Local).unwrap();
        assert!(matches!(
            receiver.try_recv().unwrap(),
            RuntimeControl::ResolveCloudConflict(CloudConflictChoice::Local)
        ));
    }
    fn entry(exe: &str, os: &str) -> crate::model::LaunchEntry {
        crate::model::LaunchEntry {
            id: None,
            executable: exe.into(),
            arguments: Some("--base 'a b'".into()),
            workingdir: None,
            launch_type: Some("default".into()),
            oslist: Some(os.into()),
            osarch: None,
            betakey: None,
        }
    }
    fn game(launch: Vec<crate::model::LaunchEntry>) -> Game {
        serde_json::from_value(json!({"appid":42,"name":"Game","playtime_minutes":0,"last_played":0,"app_type":"game",
            "installdir":"Game","installed_dir":null,"macos_supported":true,"windows_supported":true,"header_url":"","launch_metadata_known":true,"launch":launch})).unwrap()
    }
    #[test]
    fn launch_selection_uses_original_numeric_id_after_platform_and_file_checks() {
        let dir = tempfile::tempdir().unwrap();
        for filename in ["high.app", "low.app", "private.app", "windows.exe"] {
            std::fs::write(dir.path().join(filename), b"fixture").unwrap();
        }
        let mut high = entry("high.app", "macos");
        high.id = Some(19);
        let mut low = entry("low.app", "macos");
        low.id = Some(2);
        let mut missing = entry("missing.app", "macos");
        missing.id = Some(0);
        let mut private = entry("private.app", "macos");
        private.id = Some(1);
        private.betakey = Some("private".into());
        let mut windows = entry("windows.exe", "windows");
        windows.id = Some(0);
        let g = game(vec![high, private, missing, windows, low]);
        assert_eq!(launch_entry(&g, dir.path(), false).unwrap().id, Some(2));
        assert_eq!(launch_entry(&g, dir.path(), true).unwrap().id, Some(0));
    }

    #[test]
    fn legacy_launch_selection_keeps_first_matching_entry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("first"), b"fixture").unwrap();
        std::fs::write(dir.path().join("second"), b"fixture").unwrap();
        let g = game(vec![entry("first", "macos"), entry("second", "macos")]);
        assert_eq!(
            launch_entry(&g, dir.path(), false).unwrap().executable,
            "first"
        );
    }

    #[test]
    fn native_launch_rejects_legacy_unknown_cloud_metadata() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("game"), b"fixture").unwrap();
        let mut g = game(vec![entry("game", "macos")]);
        g.launch_metadata_known = false;
        assert!(launch_entry(&g, dir.path(), false).is_err());
    }

    #[test]
    fn fresh_single_app_metadata_resolves_legacy_unknown_and_known_no_cloud() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("game"), b"fixture").unwrap();
        let mut legacy = game(vec![entry("old", "macos")]);
        legacy.launch_metadata_known = false;
        legacy.playtime_minutes = 123;
        let metadata = || steam_cm_protocol::pics::AppCatalogInfo {
            appid: legacy.appid,
            name: "Fresh identity".into(),
            img_icon_url: None,
            app_type: Some("game".into()),
            installdir: Some("Fresh folder".into()),
            launch: vec![steam_cm_protocol::LaunchEntry {
                id: Some(19),
                executable: "game".into(),
                oslist: Some("macos".into()),
                ..Default::default()
            }],
            cloud_config: None,
        };
        let refreshed = game_with_fresh_launch_metadata(&legacy, metadata()).unwrap();
        assert!(refreshed.launch_metadata_known);
        assert!(refreshed.cloud_config.is_none(), "known absence is valid");
        assert_eq!(refreshed.name, "Fresh identity");
        assert_eq!(refreshed.playtime_minutes, 123);
        assert_eq!(
            launch_entry(&refreshed, dir.path(), false).unwrap().id,
            Some(19)
        );
        let mut wrong = metadata();
        wrong.appid += 1;
        assert!(game_with_fresh_launch_metadata(&legacy, wrong).is_err());
        let mut with_cloud = metadata();
        with_cloud.cloud_config =
            Some(json!({"savefiles":{"0":{"root":"MacDocuments","path":"Fresh identity"}}}));
        assert!(
            game_with_fresh_launch_metadata(&legacy, with_cloud)
                .unwrap()
                .cloud_config
                .is_some()
        );
    }

    #[tokio::test]
    async fn known_native_cache_refreshes_changed_launch_and_cloud_but_windows_stays_cached() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("new-game"), b"fixture").unwrap();
        let mut stale_entry = entry("old-game", "macos");
        stale_entry.id = Some(2);
        let mut cached = game(vec![stale_entry]);
        cached.launch_metadata_known = true;
        cached.cloud_config =
            Some(json!({"savefiles":{"0":{"root":"MacDocuments","path":"OldGame"}}}));
        let current_cloud = json!({"savefiles":{"0":{"root":"GameInstall","path":"saves"}}});
        let refreshed = game_for_launch(&cached, false, async {
            Ok(steam_cm_protocol::pics::AppCatalogInfo {
                appid: cached.appid,
                name: cached.name.clone(),
                img_icon_url: None,
                app_type: Some("game".into()),
                installdir: cached.installdir.clone(),
                launch: vec![steam_cm_protocol::LaunchEntry {
                    id: Some(19),
                    executable: "new-game".into(),
                    oslist: Some("macos".into()),
                    ..Default::default()
                }],
                cloud_config: Some(current_cloud.clone()),
            })
        })
        .await
        .unwrap();
        let selected = launch_entry(refreshed.as_ref(), dir.path(), false).unwrap();
        assert_eq!(selected.id, Some(19));
        assert_eq!(selected.executable, "new-game");
        assert_eq!(refreshed.cloud_config.as_ref(), Some(&current_cloud));

        let windows = game_for_launch(&cached, true, async {
            bail!("Windows metadata refresh must not be polled")
        })
        .await
        .unwrap();
        assert!(matches!(windows, std::borrow::Cow::Borrowed(_)));
        assert_eq!(windows.launch[0].id, Some(2));
        assert_eq!(windows.cloud_config, cached.cloud_config);
    }
    #[test]
    fn detects_actual_installed_platform_and_ignores_beta_tools() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tool.exe"), b"MZ").unwrap();
        std::fs::create_dir(dir.path().join("Game.app")).unwrap();
        let mut tool = entry("tool.exe", "windows");
        tool.launch_type = Some("editor".into());
        let mut beta = entry("tool.exe", "windows");
        beta.betakey = Some("private".into());
        let g = game(vec![
            tool,
            beta,
            entry("game.exe", "windows"),
            entry("Game.app", "windows,macos"),
        ]);
        assert_eq!(installed_platform(&g, dir.path()).as_deref(), Some("macos"));
        assert_eq!(
            launch_entry(&g, dir.path(), false).unwrap().executable,
            "Game.app"
        );
        assert!(launch_entry(&g, dir.path(), true).is_err());
        std::fs::write(dir.path().join("game.exe"), b"MZ").unwrap();
        assert_eq!(
            launch_entry(&g, dir.path(), true).unwrap().executable,
            "game.exe"
        );
        let only_windows = game(vec![entry("game.exe", "windows")]);
        assert_eq!(
            installed_platform(&only_windows, dir.path()).as_deref(),
            Some("windows")
        );
    }
    #[test]
    fn legacy_common_mac_wrapper_does_not_override_actual_windows_install() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("game.sh"), b"#!/bin/sh\nexec game_osx\n").unwrap();
        std::fs::write(dir.path().join("game.exe"), b"MZ").unwrap();
        let g = game(vec![
            entry("game.sh", "macos"),
            entry("game.exe", "windows"),
            entry("game_osx", "macos"),
            entry("Game.app", "macos"),
        ]);
        // A shared wrapper alone is not evidence that native game files exist.
        assert_eq!(
            installed_platform(&g, dir.path()).as_deref(),
            Some("windows")
        );
        std::fs::write(dir.path().join("game_osx"), [0xcf, 0xfa, 0xed, 0xfe]).unwrap();
        assert_eq!(installed_platform(&g, dir.path()).as_deref(), Some("macos"));
        std::fs::remove_file(dir.path().join("game_osx")).unwrap();
        std::fs::create_dir(dir.path().join("Game.app")).unwrap();
        assert_eq!(installed_platform(&g, dir.path()).as_deref(), Some("macos"));
        std::fs::remove_dir(dir.path().join("Game.app")).unwrap();
        std::fs::remove_file(dir.path().join("game.exe")).unwrap();
        // Some games expose only their wrapper in PICS; keep that fallback.
        assert_eq!(installed_platform(&g, dir.path()).as_deref(), Some("macos"));
    }
    #[test]
    fn native_arguments_append_once_and_windows_custom_is_left_to_notproton() {
        let options = skinos_compat::GameSettings {
            launch_arguments: "--custom 'c d'".into(),
            ..Default::default()
        };
        let entry = entry("game.exe", "windows");
        assert_eq!(
            launch_arguments(&entry, &options, false).unwrap(),
            ["--base", "a b", "--custom", "c d"]
        );
        assert_eq!(
            launch_arguments(&entry, &options, true).unwrap(),
            ["--base", "a b"]
        );
    }
    #[test]
    fn auto_respects_installed_windows_and_native_override_requires_support() {
        use skinos_downloader::InstallPlatform;
        let mut g = game(vec![entry("game.exe", "windows")]);
        g.installed_platform = Some("windows".into());
        assert_eq!(
            platform(&g, &Default::default()).unwrap(),
            InstallPlatform::Windows
        );
        g.macos_supported = false;
        g.installed_platform = None;
        let native = skinos_compat::GameSettings {
            compatibility: "native".into(),
            ..Default::default()
        };
        assert!(platform(&g, &native).is_err());
    }
    #[test]
    fn install_choice_is_native_first_independent_of_launch_preferences() {
        use skinos_downloader::InstallPlatform::{Macos, Windows};
        let mut g = game(vec![
            entry("Game.app", "macos"),
            entry("game.exe", "windows"),
        ]);
        let notproton = skinos_compat::GameSettings {
            compatibility: "notproton".into(),
            ..Default::default()
        };
        assert_eq!(platform(&g, &notproton).unwrap(), Windows);
        assert_eq!(download_platform(&g, None, false).unwrap(), Macos);
        assert_eq!(
            download_platform(&g, Some(Windows), false).unwrap(),
            Windows
        );
        assert_eq!(download_platform(&g, Some(Macos), false).unwrap(), Macos);
        g.windows_supported = false;
        assert!(download_platform(&g, Some(Windows), false).is_err());
        g.windows_supported = true;
        g.macos_supported = false;
        assert_eq!(download_platform(&g, None, false).unwrap(), Windows);
        assert!(download_platform(&g, Some(Macos), false).is_err());
        g.windows_supported = false;
        assert!(download_platform(&g, None, false).is_err());
    }
    #[test]
    fn updates_and_launch_follow_installed_variant_without_rewriting_preferences() {
        use skinos_downloader::InstallPlatform::{Macos, Windows};
        let mut g = game(vec![
            entry("Game.app", "macos"),
            entry("game.exe", "windows"),
        ]);
        g.installed_dir = Some("/unused/test/Game".into());
        for (installed, other, stale_preference) in
            [(Macos, Windows, "notproton"), (Windows, Macos, "native")]
        {
            g.installed_platform = Some(installed.os().into());
            let settings = skinos_compat::GameSettings {
                compatibility: stale_preference.into(),
                ..Default::default()
            };
            assert_eq!(platform(&g, &settings).unwrap(), installed);
            assert_eq!(download_platform(&g, None, true).unwrap(), installed);
            assert_eq!(
                download_platform(&g, Some(installed), true).unwrap(),
                installed
            );
            assert!(download_platform(&g, Some(other), true).is_err());
            assert!(download_platform(&g, Some(other), false).is_err());
            assert_eq!(settings.compatibility, stale_preference);
        }
        g.installed_platform = None;
        assert!(download_platform(&g, None, true).is_err());
        assert!(download_platform(&g, Some(Macos), true).is_err());
    }
    #[test]
    fn selected_executable_cannot_escape_game_through_symlink() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("game.exe"), b"outside").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
            assert!(relative_game_path(root.path(), "link/game.exe").is_err());
        }
        assert!(relative_game_path(root.path(), "../outside").is_err());
    }
}

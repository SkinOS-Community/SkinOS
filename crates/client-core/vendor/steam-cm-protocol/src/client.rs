use std::collections::HashMap;
use std::sync::Arc;

use tokio::{
    sync::{Mutex, mpsc},
    time::{Duration, sleep, timeout},
};

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    achievements,
    auth::{credentials, qr},
    chat,
    connection::{Connection, ConnectionRpc},
    emsg::EMsg,
    error::{Error, Result},
    friends::{self, PersonaState},
    library, pics,
    protobuf::{
        CAuthenticationDeviceDetails, CMsgClientHello, CMsgClientLicenseList, CMsgClientLogon,
        CMsgClientLogonResponse, CMsgProtoBufHeader, EAuthTokenPlatformType,
    },
    serverlist::ServerListCache,
    token::steamid_from_refresh_token,
};

/// Bound the authed `ClientGetLastPlayedTimes` call — short, since Steam normally replies in well
/// under a second; this only guards against a silent non-response.
const PLAYTIME_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound the inline `GetUserStats` (achievements) call for the same reason.
const ACHIEVEMENTS_TIMEOUT: Duration = Duration::from_secs(10);
/// Overall bound on waiting for Steam's post-login `ClientLicenseList` push (mirrors the old
/// `GetOwnedGames` 30s bound) so a stalled/missed push fails the load instead of hanging forever.
const LICENSE_LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound the inline chat send/typing service calls (fast single round-trips).
const CHAT_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound the chat history fetch (runs in a spawned task; emits empty on timeout so the UI clears).
const CHAT_HISTORY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum RunCommand {
    SetPersonaState(PersonaState),
    RequestFriendData(Vec<u64>),
    GetLibrary,
    GetPlayerAchievements(u32),
    SendMessage { steamid: u64, message: String },
    SendTyping { steamid: u64 },
    GetRecentMessages { steamid: u64 },
}

const PROTOCOL_VERSION: u32 = 65580;
const CLIENT_LANGUAGE: &str = "english";
// SteamKit EOSType::MacOSUnknown = -102. Keep signed bits in uint32 logon field.
// Do not impersonate Windows 11 (upstream default 20), or claim an older macOS version.
#[cfg(target_os = "macos")]
const CLIENT_OS_TYPE: u32 = (-102_i32) as u32;
#[cfg(target_os = "linux")]
const CLIENT_OS_TYPE: u32 = (-203_i32) as u32; // LinuxUnknown
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const CLIENT_OS_TYPE: u32 = 20;
const DEFAULT_DEVICE_NAME: &str = "SkinOs";
const DEFAULT_WEBSITE_ID: &str = "Unknown";
const DEFAULT_GAMING_DEVICE_TYPE: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMethod {
    Qr,
    Credentials { account: String, password: String },
    RefreshToken(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardKind {
    EmailCode,
    DeviceCode,
    DeviceConfirmation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedOn {
    pub steamid: u64,
    pub account_name: String,
    pub refresh_token: String,
}

#[derive(Debug)]
pub enum AuthEvent {
    QrChallenge(String),
    GuardRequired(GuardKind),
    Success(LoggedOn),
    Failure(Error),
}

#[derive(Debug)]
enum AuthCommand {
    GuardCode(String),
}

#[derive(Debug, Default)]
pub struct SteamClient {
    servers: ServerListCache,
    connection: Option<Arc<Mutex<Connection>>>,
    auth_commands: Option<mpsc::UnboundedSender<AuthCommand>>,
    account_name_hint: Option<String>,
    auth_task: Option<tokio::task::JoinHandle<()>>,
    background_tasks: Vec<tokio::task::JoinHandle<()>>,
}

const CM_CONNECT_CONCURRENCY: usize = 3;
const CM_HEDGE_DELAY: Duration = Duration::from_millis(250);

impl SteamClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_servers(servers: ServerListCache) -> Self {
        Self {
            servers,
            connection: None,
            auth_commands: None,
            account_name_hint: None,
            auth_task: None,
            background_tasks: Vec::new(),
        }
    }

    pub fn set_account_name_hint(&mut self, account_name: impl Into<String>) {
        self.account_name_hint = Some(account_name.into());
    }

    pub async fn connect(&mut self) -> Result<()> {
        if let Some(connection) = &self.connection {
            if !connection.lock().await.is_closed().await {
                return Ok(());
            }
            self.connection = None;
        }

        let mut last_error = None;
        for force_refresh in [false, true] {
            let servers = self.servers.list(force_refresh).await?;
            match connect_hedged(&servers).await {
                Ok(connection) => {
                    self.connection = Some(Arc::new(Mutex::new(connection)));
                    return Ok(());
                }
                Err(error) => last_error = Some(error),
            }
        }

        Err(last_error.unwrap_or_else(|| Error::Transport("no CM endpoints available".to_owned())))
    }

    pub async fn begin_auth(
        &mut self,
        method: AuthMethod,
    ) -> Result<mpsc::UnboundedReceiver<AuthEvent>> {
        self.connect().await?;

        let connection = self
            .connection
            .as_ref()
            .cloned()
            .ok_or_else(|| Error::Transport("connection missing after connect".to_owned()))?;
        let account_name_hint = self.account_name_hint.clone();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        self.auth_commands = Some(command_tx);

        self.auth_task = Some(tokio::spawn(async move {
            let result = match method {
                AuthMethod::Qr => run_qr_auth(connection, event_tx.clone()).await,
                AuthMethod::Credentials { account, password } => {
                    run_credentials_auth(
                        connection,
                        event_tx.clone(),
                        command_rx,
                        account,
                        password,
                    )
                    .await
                }
                AuthMethod::RefreshToken(refresh_token) => {
                    run_refresh_token_auth(connection, refresh_token, account_name_hint).await
                }
            };

            match result {
                Ok(logged_on) => {
                    let _ = event_tx.send(AuthEvent::Success(logged_on));
                }
                Err(error) => {
                    let _ = event_tx.send(AuthEvent::Failure(error));
                }
            }
        }));

        Ok(event_rx)
    }

    /// SkinOs: explicit cancellation must also stop the authentication poller.
    pub fn disconnect(&mut self) {
        if let Some(task) = self.auth_task.take() {
            task.abort();
        }
        for task in self.background_tasks.drain(..) {
            task.abort();
        }
        self.auth_commands = None;
        self.connection = None;
    }

    /// Access for first-party adapters; never serialize this session to the UI.
    pub fn connection(&self) -> Option<Arc<Mutex<Connection>>> {
        self.connection.clone()
    }

    pub fn submit_guard_code(&self, code: impl Into<String>) -> Result<()> {
        let sender = self
            .auth_commands
            .as_ref()
            .ok_or_else(|| Error::Authentication("no guard flow is active".to_owned()))?;
        sender
            .send(AuthCommand::GuardCode(code.into()))
            .map_err(|_| Error::Authentication("guard flow is no longer active".to_owned()))
    }

    pub async fn run(
        &mut self,
        mut commands: UnboundedReceiver<RunCommand>,
        events: UnboundedSender<crate::friends::FriendsEvent>,
    ) -> Result<()> {
        let connection = self
            .connection
            .as_ref()
            .cloned()
            .ok_or_else(|| Error::Transport("no active connection".to_owned()))?;

        // Pull the incoming receiver out so we can select over it without
        // holding &mut connection (which would conflict with send_message &self borrows).
        let mut incoming = connection.lock().await.take_incoming();

        // Privacy default: the first status frame is invisible, including on reconnect.
        {
            let conn = connection.lock().await;
            let state = conn.state_snapshot().await;
            let (header, body) = friends::build_change_status(&state, PersonaState::Invisible);
            conn.send_message(EMsg::ClientChangeStatus, &header, &body)
                .await?;
        }

        let deferred = connection.lock().await.take_auth_events();
        for packet in deferred {
            handle_session_packet(packet, &connection, &events).await?;
        }
        loop {
            tokio::select! {
                packet = incoming.recv() => {
                    match packet {
                        Some(Ok(pkt)) => {
                            handle_session_packet(pkt, &connection, &events).await?;
                        }
                        Some(Err(e)) => return Err(e),
                        None => return Ok(()),
                    }
                }
                cmd = commands.recv() => {
                    match cmd {
                        Some(RunCommand::SetPersonaState(state)) => {
                            let conn = connection.lock().await;
                            let conn_state = conn.state_snapshot().await;
                            let (header, body) = friends::build_change_status(&conn_state, state);
                            conn.send_message(EMsg::ClientChangeStatus, &header, &body).await?;
                        }
                        Some(RunCommand::RequestFriendData(ids)) => {
                            let conn = connection.lock().await;
                            let conn_state = conn.state_snapshot().await;
                            let (header, body) = friends::build_request_friend_data(&conn_state, ids);
                            conn.send_message(EMsg::ClientRequestFriendData, &header, &body).await?;
                        }
                        Some(RunCommand::GetLibrary) => {
                            let connection_clone = Arc::clone(&connection);
                            let events_clone = events.clone();
                            self.background_tasks.retain(|task| !task.is_finished());
                            self.background_tasks.push(tokio::spawn(async move {
                                match load_library(connection_clone, events_clone.clone()).await {
                                    Ok(games) => {
                                        let _ = events_clone
                                            .send(friends::FriendsEvent::OwnedGames(games));
                                    }
                                    Err(error) => {
                                        tracing::warn!("GetLibrary failed: {error}");
                                        let _ = events_clone
                                            .send(friends::FriendsEvent::LibraryError(error.to_string()));
                                    }
                                }
                            }));
                        }
                        Some(RunCommand::GetPlayerAchievements(appid)) => {
                            let conn = connection.lock().await;
                            let state = conn.state_snapshot().await;
                            // Runs inline in the command loop, so a hang would block every later
                            // command until disconnect. Bound it and always emit a result so the
                            // UI clears its loading state.
                            let achievements = match timeout(
                                ACHIEVEMENTS_TIMEOUT,
                                achievements::get_player_achievements(&conn, &state, appid),
                            )
                            .await
                            {
                                Ok(Ok(achievements)) => achievements,
                                Ok(Err(e)) => {
                                    tracing::warn!("GetPlayerAchievements({appid}) failed: {e}");
                                    vec![]
                                }
                                Err(_) => {
                                    tracing::warn!("GetPlayerAchievements({appid}) timed out");
                                    vec![]
                                }
                            };
                            let _ = events.send(friends::FriendsEvent::PlayerAchievements {
                                appid,
                                achievements,
                            });
                        }
                        Some(RunCommand::SendMessage { steamid, message }) => {
                            // Inline single round-trip (mirrors GetPlayerAchievements). Bounded so a
                            // silent non-response can't wedge later commands; failures are logged.
                            let conn = connection.lock().await;
                            let state = conn.state_snapshot().await;
                            match timeout(
                                CHAT_SEND_TIMEOUT,
                                chat::send_message(&conn, &state, steamid, message),
                            )
                            .await
                            {
                                Ok(Ok(sent)) => {
                                    let _ = events.send(friends::FriendsEvent::MessageSent(sent));
                                }
                                Ok(Err(e)) => { let _=events.send(friends::FriendsEvent::SocialError { operation:"chat_send_failed",steamid,error:e.to_string() }); }
                                Err(_) => { let _=events.send(friends::FriendsEvent::SocialError { operation:"chat_send_failed",steamid,error:"Steam message send timed out; not retried".into() }); }
                            }
                        }
                        Some(RunCommand::SendTyping { steamid }) => {
                            // Fire-and-forget in a spawned task: typing pings are high-frequency and
                            // best-effort, so they must never block the receive path or later
                            // commands the way an inline round-trip would. Ordering is irrelevant.
                            let connection_clone = Arc::clone(&connection);
                            tokio::spawn(async move {
                                let conn = connection_clone.lock().await;
                                let state = conn.state_snapshot().await;
                                match timeout(
                                    CHAT_SEND_TIMEOUT,
                                    chat::send_typing(&conn, &state, steamid),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(e)) => tracing::debug!("SendTyping({steamid}) failed: {e}"),
                                    Err(_) => tracing::debug!("SendTyping({steamid}) timed out"),
                                }
                            });
                        }
                        Some(RunCommand::GetRecentMessages { steamid }) => {
                            // Spawn (mirrors GetLibrary) so a slow history fetch can't block the
                            // select loop. Always emit a result so the UI clears its loading state.
                            let connection_clone = Arc::clone(&connection);
                            let events_clone = events.clone();
                            tokio::spawn(async move {
                                let messages = {
                                    let conn = connection_clone.lock().await;
                                    let state = conn.state_snapshot().await;
                                    match timeout(
                                        CHAT_HISTORY_TIMEOUT,
                                        chat::get_recent_messages(&conn, &state, steamid),
                                    )
                                    .await
                                    {
                                        Ok(Ok(messages)) => messages,
                                        Ok(Err(e)) => {
                                            let _=events_clone.send(friends::FriendsEvent::SocialError { operation:"chat_history_failed",steamid,error:e.to_string() });
                                            return;
                                        }
                                        Err(_) => {
                                            let _=events_clone.send(friends::FriendsEvent::SocialError { operation:"chat_history_failed",steamid,error:"Steam chat history timed out".into() });
                                            return;
                                        }
                                    }
                                };
                                let _ = events_clone.send(friends::FriendsEvent::RecentMessages {
                                    steamid,
                                    messages,
                                });
                            });
                        }
                        None => return Ok(()),
                    }
                }
            }
        }
    }
}

async fn handle_session_packet(
    pkt: crate::message::Packet,
    connection: &Arc<Mutex<Connection>>,
    events: &UnboundedSender<friends::FriendsEvent>,
) -> Result<()> {
    if pkt.emsg == EMsg::ClientLoggedOff.raw() {
        let logged_off = pkt.decode_body::<crate::protobuf::CMsgClientLoggedOff>()?;
        return Err(Error::Authentication(format!(
            "Steam logged this session off (result {})",
            logged_off.eresult.unwrap_or(2)
        )));
    }
    if pkt.emsg == EMsg::ClientLicenseList.raw()
        && let Some(package_ids) = decode_license_list_packages(&pkt)
    {
        let conn = connection.lock().await;
        conn.set_package_ids(package_ids).await;
    }

    if let Some(event) = friends::decode(&pkt) {
        // When the friends list arrives, immediately request persona data.
        if let friends::FriendsEvent::FriendsList {
            friends: ref friend_list,
            ..
        } = event
        {
            let ids: Vec<u64> = friend_list
                .iter()
                .filter(|f| matches!(f.relationship, 2 | 3))
                .map(|f| f.steamid)
                .collect();
            if !ids.is_empty() {
                let conn = connection.lock().await;
                let state = conn.state_snapshot().await;
                let (header, body) = friends::build_request_friend_data(&state, ids);
                let _ = conn
                    .send_message(EMsg::ClientRequestFriendData, &header, &body)
                    .await;
            }
        }
        let _ = events.send(event);
    } else if let Some(batch) = crate::notifications::decode_incoming(&pkt) {
        let _ = events.send(friends::FriendsEvent::SteamNotifications(batch));
    } else if let Some(event) = chat::decode_incoming(&pkt) {
        // Unsolicited friend message / typing push (EMsg 146 ServiceMethod).
        let _ = events.send(event);
    }
    Ok(())
}

fn decode_license_list_packages(packet: &crate::message::Packet) -> Option<Vec<u32>> {
    let msg = match packet.decode_body::<CMsgClientLicenseList>() {
        Ok(msg) => msg,
        Err(error) => {
            tracing::warn!("ClientLicenseList decode failed: {error}");
            return None;
        }
    };

    let package_ids: Vec<u32> = msg
        .licenses
        .iter()
        .filter_map(|license| license.package_id)
        .filter(|package_id| *package_id != 0)
        .collect();

    tracing::info!(
        licenses = msg.licenses.len(),
        package_ids = package_ids.len(),
        "ClientLicenseList received"
    );

    Some(package_ids)
}

async fn connect_hedged(servers: &[crate::serverlist::CmServer]) -> Result<Connection> {
    let mut iter = servers.iter();
    let mut in_flight = tokio::task::JoinSet::new();
    let mut last_error = None;

    if let Some(first) = iter.next() {
        let url = first.websocket_url();
        in_flight.spawn(async move { connect_and_hello(&url).await });
    }

    loop {
        if in_flight.is_empty() {
            return Err(last_error
                .unwrap_or_else(|| Error::Transport("no CM endpoints available".to_owned())));
        }

        let hedge_ready = in_flight.len() < CM_CONNECT_CONCURRENCY && iter.len() > 0;
        if hedge_ready {
            tokio::select! {
                joined = in_flight.join_next() => {
                    match joined {
                        Some(Ok(Ok(connection))) => {
                            in_flight.abort_all();
                            return Ok(connection);
                        }
                        Some(Ok(Err(error))) => last_error = Some(error),
                        Some(Err(error)) => last_error = Some(Error::Transport(error.to_string())),
                        None => {}
                    }
                }
                () = sleep(CM_HEDGE_DELAY) => {}
            }
            if in_flight.len() < CM_CONNECT_CONCURRENCY
                && let Some(next) = iter.next()
            {
                let url = next.websocket_url();
                in_flight.spawn(async move { connect_and_hello(&url).await });
            }
        } else {
            match in_flight.join_next().await {
                Some(Ok(Ok(connection))) => {
                    in_flight.abort_all();
                    return Ok(connection);
                }
                Some(Ok(Err(error))) => last_error = Some(error),
                Some(Err(error)) => last_error = Some(Error::Transport(error.to_string())),
                None => {}
            }
            if let Some(next) = iter.next() {
                let url = next.websocket_url();
                in_flight.spawn(async move { connect_and_hello(&url).await });
            }
        }
    }
}

async fn connect_and_hello(url: &str) -> Result<Connection> {
    let connection = Connection::connect(url).await?;
    connection
        .send_message(
            EMsg::ClientHello,
            &CMsgProtoBufHeader::default(),
            &CMsgClientHello {
                protocol_version: Some(PROTOCOL_VERSION),
            },
        )
        .await?;
    Ok(connection)
}

async fn load_library(
    connection: Arc<Mutex<Connection>>,
    events: UnboundedSender<crate::friends::FriendsEvent>,
) -> Result<Vec<friends::ProtocolGame>> {
    let rpc = connection.lock().await.rpc();
    let state = rpc.state_snapshot().await;

    let playtimes_fut = async {
        // Bounded so a silently-ignored service method can't freeze the whole pipeline. On
        // timeout/error, load the library without playtime — names and icons still resolve.
        let playtimes = match timeout(
            PLAYTIME_TIMEOUT,
            library::get_last_played_times(&rpc, &state),
        )
        .await
        {
            Ok(Ok(playtimes)) => {
                tracing::info!(
                    games = playtimes.len(),
                    "ClientGetLastPlayedTimes returned playtime data"
                );
                playtimes
            }
            Ok(Err(error)) => {
                tracing::warn!("ClientGetLastPlayedTimes failed: {error}");
                HashMap::new()
            }
            Err(_) => {
                tracing::warn!(
                    "ClientGetLastPlayedTimes timed out; loading library without playtime"
                );
                HashMap::new()
            }
        };
        let recently_played = library::recently_played_games(&playtimes);
        let _ = events.send(friends::FriendsEvent::RecentlyPlayedGames(
            recently_played.clone(),
        ));
        (playtimes, recently_played.len())
    };

    let catalog_fut = async {
        let package_ids = wait_for_package_ids(&rpc).await?;
        let catalog_state = rpc.state_snapshot().await;
        pics::load_owned_app_catalog(&rpc, &catalog_state, package_ids).await
    };

    let ((playtimes, recently_played_len), catalog_res) = tokio::join!(playtimes_fut, catalog_fut);
    let catalog = catalog_res?;

    let games = library::merge_catalog_and_playtimes(catalog, &playtimes);
    tracing::info!(
        games = games.len(),
        recently_played = recently_played_len,
        "CM library pipeline completed"
    );

    Ok(games)
}

async fn wait_for_package_ids(rpc: &ConnectionRpc) -> Result<Vec<u32>> {
    let notify = rpc.license_notify();

    let wait = async {
        loop {
            // Register interest BEFORE checking state. `notify_waiters()` stores no permit, so a
            // notification that fires between the state read and the await would otherwise be
            // missed. Enabling the future first closes that race.
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let state = rpc.state_snapshot().await;
            if let Some(reason) = state.close_reason {
                return Err(Error::Transport(reason));
            }
            if state.license_list_received {
                return Ok(state.package_ids);
            }

            notified.await;
        }
    };

    match timeout(LICENSE_LIST_TIMEOUT, wait).await {
        Ok(result) => result,
        Err(_) => Err(Error::Transport(
            "timed out waiting for ClientLicenseList".to_owned(),
        )),
    }
}

async fn run_qr_auth(
    connection: Arc<Mutex<Connection>>,
    event_tx: mpsc::UnboundedSender<AuthEvent>,
) -> Result<LoggedOn> {
    let mut challenge = {
        let connection = connection.lock().await;
        qr::begin(
            &connection,
            DEFAULT_DEVICE_NAME,
            EAuthTokenPlatformType::KEAuthTokenPlatformTypeSteamClient as i32,
            build_device_details(),
            DEFAULT_WEBSITE_ID,
        )
        .await?
    };

    let _ = event_tx.send(AuthEvent::QrChallenge(challenge.challenge_url.clone()));

    loop {
        sleep(challenge.interval).await;
        let poll_result = {
            let connection = connection.lock().await;
            qr::poll(&connection, &mut challenge).await?
        };

        match poll_result {
            qr::PollState::Pending { challenge_changed } => {
                if challenge_changed {
                    let _ = event_tx.send(AuthEvent::QrChallenge(challenge.challenge_url.clone()));
                }
            }
            qr::PollState::Complete(completed) => {
                let mut connection = connection.lock().await;
                return log_on_with_token(
                    &mut connection,
                    &completed.refresh_token,
                    Some(completed.account_name),
                )
                .await;
            }
        }
    }
}

async fn run_credentials_auth(
    connection: Arc<Mutex<Connection>>,
    event_tx: mpsc::UnboundedSender<AuthEvent>,
    mut command_rx: mpsc::UnboundedReceiver<AuthCommand>,
    account: String,
    password: String,
) -> Result<LoggedOn> {
    let session = {
        let connection = connection.lock().await;
        credentials::begin(
            &connection,
            &account,
            &password,
            DEFAULT_DEVICE_NAME,
            build_device_details(),
            DEFAULT_WEBSITE_ID,
        )
        .await?
    };

    if let Some(kind) = session.preferred_guard_kind() {
        let _ = event_tx.send(AuthEvent::GuardRequired(kind.clone()));
        match kind {
            GuardKind::EmailCode | GuardKind::DeviceCode => {
                let AuthCommand::GuardCode(code) = command_rx
                    .recv()
                    .await
                    .ok_or_else(|| Error::Authentication("guard flow cancelled".to_owned()))?;
                let connection = connection.lock().await;
                credentials::submit_guard_code(&connection, &session, &code, kind).await?;
            }
            GuardKind::DeviceConfirmation => {}
        }
    }

    loop {
        sleep(session.interval).await;
        let poll_result = {
            let connection = connection.lock().await;
            credentials::poll(&connection, &session).await?
        };

        if let Some(completed) = poll_result {
            let mut connection = connection.lock().await;
            return log_on_with_token(
                &mut connection,
                &completed.refresh_token,
                Some(completed.account_name),
            )
            .await;
        }
    }
}

async fn run_refresh_token_auth(
    connection: Arc<Mutex<Connection>>,
    refresh_token: String,
    account_name_hint: Option<String>,
) -> Result<LoggedOn> {
    let mut connection = connection.lock().await;
    log_on_with_token(&mut connection, &refresh_token, account_name_hint).await
}

async fn log_on_with_token(
    connection: &mut Connection,
    refresh_token: &str,
    account_name: Option<String>,
) -> Result<LoggedOn> {
    let steamid = steamid_from_refresh_token(refresh_token).ok_or_else(|| {
        Error::Authentication("refresh token did not contain a valid steamid".to_owned())
    })?;
    let account_name = account_name.unwrap_or_default();

    let header = CMsgProtoBufHeader {
        steamid: Some(steamid),
        ..Default::default()
    };
    let body = CMsgClientLogon {
        protocol_version: Some(PROTOCOL_VERSION),
        client_language: Some(CLIENT_LANGUAGE.to_owned()),
        client_os_type: Some(CLIENT_OS_TYPE),
        client_supplied_steam_id: Some(steamid),
        machine_id: Some(machine_id()),
        account_name: if account_name.is_empty() {
            None
        } else {
            Some(account_name.clone())
        },
        should_remember_password: Some(true),
        supports_rate_limit_response: Some(true),
        access_token: Some(refresh_token.to_owned()),
        gaming_device_type: Some(DEFAULT_GAMING_DEVICE_TYPE),
        // Opt into Steam's "new chat" (unified ChatRoom/FriendMessages). This is the *only*
        // opt-in for real-time message pushes: without it Steam does not push
        // `FriendMessagesClient.IncomingMessage#1` to this session (matches node-steam-user, which
        // sets `chat_mode: 2`). Sending and history fetch work without it; live receive does not.
        chat_mode: Some(2),
        ..Default::default()
    };

    connection
        .send_message(EMsg::ClientLogon, &header, &body)
        .await?;

    loop {
        let packet = connection.next_event().await.ok_or(Error::Closed)??;
        // License pushes may precede the logon acknowledgement on token restore.
        // The auth loop must not consume and discard this one-time account state.
        if packet.emsg == EMsg::ClientLicenseList.raw()
            && let Some(packages) = decode_license_list_packages(&packet)
        {
            connection.set_package_ids(packages).await;
            continue;
        }
        if packet.emsg == EMsg::ClientLoggedOff.raw() {
            let logged_off = packet.decode_body::<crate::protobuf::CMsgClientLoggedOff>()?;
            return Err(Error::Authentication(format!(
                "Steam logged this session off (result {})",
                logged_off.eresult.unwrap_or(2)
            )));
        }
        if packet.emsg != EMsg::ClientLogOnResponse.raw() {
            if friends::decode(&packet).is_some()
                || chat::decode_incoming(&packet).is_some()
                || crate::notifications::decode_incoming(&packet).is_some()
            {
                connection.defer_auth_event(packet)?;
            }
            continue;
        }

        let response = packet.decode_body::<CMsgClientLogonResponse>()?;
        if response.eresult.unwrap_or_default() != 1 {
            return Err(Error::Authentication(format!(
                "ClientLogOn failed with eresult {}",
                response.eresult.unwrap_or_default()
            )));
        }

        let client_session_id = packet.header.client_sessionid.ok_or(Error::MissingField(
            "ClientLogOnResponse proto header client_sessionid",
        ))?;
        let heartbeat_seconds = response
            .heartbeat_seconds
            .or(response.legacy_out_of_game_heartbeat_seconds)
            .ok_or(Error::MissingField(
                "CMsgClientLogonResponse.heartbeat_seconds",
            ))?;

        connection
            .set_logged_on(steamid, client_session_id, heartbeat_seconds)
            .await?;

        return Ok(LoggedOn {
            steamid,
            account_name,
            refresh_token: refresh_token.to_owned(),
        });
    }
}

fn build_device_details() -> CAuthenticationDeviceDetails {
    CAuthenticationDeviceDetails {
        device_friendly_name: Some(DEFAULT_DEVICE_NAME.to_owned()),
        platform_type: Some(EAuthTokenPlatformType::KEAuthTokenPlatformTypeSteamClient as i32),
        os_type: Some(CLIENT_OS_TYPE as i32),
        gaming_device_type: Some(DEFAULT_GAMING_DEVICE_TYPE),
        client_count: Some(1),
        machine_id: Some(machine_id()),
        app_type: None,
    }
}

fn machine_id() -> Vec<u8> {
    b"steamie".to_vec()
}

impl Drop for SteamClient {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
mod skinos_restore_tests {
    use super::*;
    use crate::message::encode_message;
    use crate::protobuf::c_msg_client_license_list;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use futures_util::{SinkExt, StreamExt};

    #[tokio::test]
    async fn restore_preserves_license_list_received_before_logon_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap();
            let license = CMsgClientLicenseList {
                licenses: vec![c_msg_client_license_list::License {
                    package_id: Some(123),
                    ..Default::default()
                }],
                ..Default::default()
            };
            socket
                .send(tokio_tungstenite::tungstenite::Message::Binary(
                    encode_message(
                        EMsg::ClientLicenseList,
                        &CMsgProtoBufHeader::default(),
                        &license,
                    )
                    .unwrap(),
                ))
                .await
                .unwrap();
            let friends = crate::protobuf::CMsgClientFriendsList {
                friends: vec![crate::protobuf::c_msg_client_friends_list::Friend {
                    ulfriendid: Some(76561198000000002),
                    efriendrelationship: Some(3),
                }],
                ..Default::default()
            };
            socket
                .send(tokio_tungstenite::tungstenite::Message::Binary(
                    encode_message(
                        EMsg::ClientFriendsList,
                        &CMsgProtoBufHeader::default(),
                        &friends,
                    )
                    .unwrap(),
                ))
                .await
                .unwrap();
            let logon = CMsgClientLogonResponse {
                eresult: Some(1),
                heartbeat_seconds: Some(30),
                ..Default::default()
            };
            let header = CMsgProtoBufHeader {
                client_sessionid: Some(7),
                ..Default::default()
            };
            socket
                .send(tokio_tungstenite::tungstenite::Message::Binary(
                    encode_message(EMsg::ClientLogOnResponse, &header, &logon).unwrap(),
                ))
                .await
                .unwrap();
            let _ = stopped.await;
        });
        let mut connection = Connection::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let token = format!(
            "header.{}.signature",
            URL_SAFE_NO_PAD.encode(r#"{"sub":"76561198000000000"}"#)
        );
        tokio::time::timeout(
            Duration::from_secs(2),
            log_on_with_token(&mut connection, &token, Some("test".into())),
        )
        .await
        .unwrap()
        .unwrap();
        let state = connection.state_snapshot().await;
        let _ = stop.send(());
        server.await.unwrap();
        assert!(
            state.license_list_received,
            "restore discarded the license list before ClientLogOnResponse"
        );
        assert_eq!(state.package_ids, vec![123]);
        let early = connection.take_auth_events();
        assert_eq!(early.len(), 1, "pre-logon friend list was discarded");
        assert!(matches!(
            friends::decode(&early[0]),
            Some(friends::FriendsEvent::FriendsList {
                incremental: false,
                ..
            })
        ));
    }
}

#[cfg(test)]
mod skinos_presence_tests {
    use super::*;
    use crate::{message::decode_frame, protobuf::CMsgClientChangeStatus};
    use futures_util::StreamExt;
    #[tokio::test]
    async fn first_presence_frame_is_invisible_without_transient_online() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let frame = socket.next().await.unwrap().unwrap().into_data();
            let packet = decode_frame(&frame).unwrap().remove(0);
            assert_eq!(packet.emsg, EMsg::ClientChangeStatus.raw());
            assert_eq!(
                packet
                    .decode_body::<CMsgClientChangeStatus>()
                    .unwrap()
                    .persona_state,
                Some(7)
            );
            // No further commands were issued: any second status frame is a privacy regression.
            assert!(
                timeout(Duration::from_millis(100), socket.next())
                    .await
                    .is_err()
            );
        });
        let connection = Connection::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let mut client = SteamClient::new();
        client.connection = Some(Arc::new(Mutex::new(connection)));
        let (_commands, rx) = mpsc::unbounded_channel();
        let (events, _) = mpsc::unbounded_channel();
        let run = tokio::spawn(async move { client.run(rx, events).await });
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        run.abort();
    }
}

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use crate::{
    connection::{Connection, ConnectionState},
    emsg::EMsg,
    error::{Error, Result},
    friends::{LaunchEntry, ProtocolDlc},
    kv::{self, KVValue},
    protobuf::{
        CMsgClientPicsAccessTokenRequest, CMsgClientPicsAccessTokenResponse,
        CMsgClientPicsProductInfoRequest, CMsgClientPicsProductInfoResponse, CMsgProtoBufHeader,
        c_msg_client_pics_product_info_request,
    },
};

const ACCESS_TOKEN_BATCH_SIZE: usize = 250;
const PRODUCT_INFO_BATCH_SIZE: usize = 100;
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppCatalogInfo {
    pub appid: u32,
    pub name: String,
    pub img_icon_url: Option<String>,
    /// Appinfo `common.header_image` path (for example `<sha1>/header.jpg` or `header.jpg`).
    pub header_image: Option<String>,
    /// Steam appinfo `common.type`, lowercased ("game", "application", "tool", "dlc", …).
    /// `None` when the app's product info was never resolved or carried no type.
    pub app_type: Option<String>,
    /// Appinfo `config.installdir` — the game's folder name under `steamapps/common/`.
    pub installdir: Option<String>,
    /// Appinfo `config/launch` entries — used by the direct (no-Steam) launch path.
    pub launch: Vec<LaunchEntry>,
    /// Raw appinfo `ufs` object, retaining numbered savefiles and root overrides.
    pub cloud_config: Option<serde_json::Value>,
    /// Parent AppID when this app is a DLC (`common.parent` / `extended.dlcforappid`).
    pub parent_appid: Option<u32>,
    /// DLC AppIDs declared on a parent app (`extended.listofdlc` / `depots.*.dlcappid`).
    pub dlc_appids: Vec<u32>,
    /// Parent depots tagged with `dlcappid`: `(depot_id, dlc_appid)`.
    pub dlc_depots: Vec<(u32, u32)>,
    /// Owned DLCs resolved and attached to this app.
    pub dlcs: Vec<ProtocolDlc>,
}

/// Library entries we surface: real games plus owned software/tools. DLC, soundtracks (music),
/// videos, demos, configs, etc. are dropped — as are never-resolved empty rows. A named app whose
/// type we couldn't read is kept so a parse miss never silently loses a real game.
fn is_library_entry(app: &AppCatalogInfo) -> bool {
    match app.app_type.as_deref() {
        Some("game" | "application" | "tool") => true,
        Some(_) => false,
        None => !app.name.is_empty(),
    }
}

pub async fn load_owned_app_catalog(
    connection: &Connection,
    state: &ConnectionState,
    package_ids: Vec<u32>,
) -> Result<Vec<AppCatalogInfo>> {
    let package_ids = normalized_ids(package_ids);
    if package_ids.is_empty() {
        return Ok(vec![]);
    }

    tracing::info!(
        packages = package_ids.len(),
        "PICS library package resolution started"
    );

    let package_tokens = access_tokens_for_packages(connection, state, &package_ids).await?;
    let appids = resolve_package_appids(connection, state, &package_ids, &package_tokens).await?;
    if appids.is_empty() {
        tracing::warn!(
            packages = package_ids.len(),
            "PICS package resolution returned no appids"
        );
        return Ok(vec![]);
    }

    tracing::info!(
        packages = package_ids.len(),
        appids = appids.len(),
        "PICS package resolution completed"
    );

    let app_tokens = access_tokens_for_apps(connection, state, &appids).await?;
    let apps = resolve_app_infos(connection, state, &appids, &app_tokens).await?;

    tracing::info!(
        appids = appids.len(),
        apps = apps.len(),
        "PICS app info resolution completed"
    );

    Ok(apps)
}

async fn access_tokens_for_packages(
    connection: &Connection,
    state: &ConnectionState,
    package_ids: &[u32],
) -> Result<HashMap<u32, u64>> {
    let mut tokens = HashMap::new();

    for chunk in package_ids.chunks(ACCESS_TOKEN_BATCH_SIZE) {
        let response = request_access_tokens(connection, state, vec![], chunk.to_vec()).await?;
        for token in response.package_access_tokens {
            if let (Some(packageid), Some(access_token)) = (token.packageid, token.access_token) {
                tokens.insert(packageid, access_token);
            }
        }
        if !response.package_denied_tokens.is_empty() {
            tracing::debug!(
                denied = response.package_denied_tokens.len(),
                "PICS package access tokens denied"
            );
        }
    }

    Ok(tokens)
}

async fn access_tokens_for_apps(
    connection: &Connection,
    state: &ConnectionState,
    appids: &[u32],
) -> Result<HashMap<u32, u64>> {
    let mut tokens = HashMap::new();

    for chunk in appids.chunks(ACCESS_TOKEN_BATCH_SIZE) {
        let response = request_access_tokens(connection, state, chunk.to_vec(), vec![]).await?;
        for token in response.app_access_tokens {
            if let (Some(appid), Some(access_token)) = (token.appid, token.access_token) {
                tokens.insert(appid, access_token);
            }
        }
        if !response.app_denied_tokens.is_empty() {
            tracing::debug!(
                denied = response.app_denied_tokens.len(),
                "PICS app access tokens denied"
            );
        }
    }

    Ok(tokens)
}

async fn request_access_tokens(
    connection: &Connection,
    state: &ConnectionState,
    appids: Vec<u32>,
    packageids: Vec<u32>,
) -> Result<CMsgClientPicsAccessTokenResponse> {
    let request = CMsgClientPicsAccessTokenRequest { packageids, appids };
    let packet = tokio::time::timeout(
        STREAM_TIMEOUT,
        connection.request(
            EMsg::ClientPICSAccessTokenRequest,
            session_header(state),
            &request,
        ),
    )
    .await
    .map_err(|_| Error::Transport("PICS access-token request timed out".into()))??;
    packet.decode_body()
}

async fn resolve_package_appids(
    connection: &Connection,
    state: &ConnectionState,
    package_ids: &[u32],
    package_tokens: &HashMap<u32, u64>,
) -> Result<Vec<u32>> {
    let mut appids = HashSet::new();
    let mut empty_parse_logs = 0usize;

    for chunk in package_ids.chunks(PRODUCT_INFO_BATCH_SIZE) {
        let packages = chunk
            .iter()
            .map(
                |package_id| c_msg_client_pics_product_info_request::PackageInfo {
                    packageid: Some(*package_id),
                    access_token: Some(package_tokens.get(package_id).copied().unwrap_or_default()),
                },
            )
            .collect();

        let responses = request_product_info_stream(
            connection,
            state,
            CMsgClientPicsProductInfoRequest {
                packages,
                apps: vec![],
                meta_data_only: Some(false),
                num_prev_failed: Some(0),
                obsolete_supports_package_tokens: Some(1),
                sequence_number: Some(1),
                single_response: Some(false),
            },
        )
        .await?;

        for response in responses {
            for package in response.packages {
                let packageid = package.packageid.unwrap_or_default();
                if let Some(buffer) = package.buffer {
                    match parse_package_appids(&buffer) {
                        Some(package_appids) if !package_appids.is_empty() => {
                            appids.extend(package_appids);
                        }
                        Some(_) if empty_parse_logs < 3 => {
                            empty_parse_logs += 1;
                            tracing::debug!(
                                packageid,
                                buffer_len = buffer.len(),
                                buffer_prefix = hex_prefix(&buffer, 96),
                                "PICS package buffer parsed but contained no appids"
                            );
                        }
                        None if empty_parse_logs < 3 => {
                            empty_parse_logs += 1;
                            tracing::warn!(
                                packageid,
                                buffer_len = buffer.len(),
                                buffer_prefix = hex_prefix(&buffer, 96),
                                "PICS package buffer binary KV parse failed"
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    Ok(normalized_ids(appids))
}

async fn resolve_app_infos(
    connection: &Connection,
    state: &ConnectionState,
    appids: &[u32],
    app_tokens: &HashMap<u32, u64>,
) -> Result<Vec<AppCatalogInfo>> {
    let mut parsed_count = 0usize;
    let mut named_count = 0usize;
    let mut empty_name_logs = 0usize;
    let mut apps_by_id: HashMap<u32, AppCatalogInfo> = appids
        .iter()
        .map(|appid| {
            (
                *appid,
                AppCatalogInfo {
                    appid: *appid,
                    ..Default::default()
                },
            )
        })
        .collect();

    for chunk in appids.chunks(PRODUCT_INFO_BATCH_SIZE) {
        let apps = chunk
            .iter()
            .map(|appid| c_msg_client_pics_product_info_request::AppInfo {
                appid: Some(*appid),
                access_token: Some(app_tokens.get(appid).copied().unwrap_or_default()),
                only_public_obsolete: Some(false),
            })
            .collect();

        let responses = request_product_info_stream(
            connection,
            state,
            CMsgClientPicsProductInfoRequest {
                packages: vec![],
                apps,
                meta_data_only: Some(false),
                num_prev_failed: Some(0),
                obsolete_supports_package_tokens: Some(1),
                sequence_number: Some(1),
                single_response: Some(false),
            },
        )
        .await?;

        for response in responses {
            for app in response.apps {
                let Some(appid) = app.appid else { continue };
                let Some(buffer) = app.buffer else { continue };
                match parse_app_info(appid, &buffer) {
                    Some(parsed) => {
                        parsed_count += 1;
                        if parsed.name.is_empty() {
                            if empty_name_logs < 3 {
                                empty_name_logs += 1;
                                tracing::debug!(
                                    appid,
                                    buffer_len = buffer.len(),
                                    buffer_prefix = hex_prefix(&buffer, 128),
                                    "PICS app-info parsed without a name"
                                );
                            }
                        } else {
                            named_count += 1;
                        }
                        apps_by_id.insert(appid, parsed);
                    }
                    None if empty_name_logs < 3 => {
                        empty_name_logs += 1;
                        tracing::debug!(
                            appid,
                            buffer_len = buffer.len(),
                            buffer_prefix = hex_prefix(&buffer, 128),
                            "PICS app-info parse failed"
                        );
                    }
                    None => {}
                }
            }
        }
    }

    let mut apps: Vec<AppCatalogInfo> = apps_by_id.into_values().collect();
    attach_owned_dlcs(&mut apps);
    let before_filter = apps.len();
    apps.retain(is_library_entry);
    let dropped = before_filter - apps.len();
    apps.sort_by_key(|app| app.appid);
    tracing::info!(
        appids = appids.len(),
        parsed = parsed_count,
        named = named_count,
        "PICS app info parsing completed"
    );
    tracing::info!(
        kept = apps.len(),
        dropped,
        "PICS type filter (dropped dlc/music/video/empty rows)"
    );
    Ok(apps)
}

async fn request_product_info_stream(
    connection: &Connection,
    state: &ConnectionState,
    request: CMsgClientPicsProductInfoRequest,
) -> Result<Vec<CMsgClientPicsProductInfoResponse>> {
    let (job_id, mut rx) = connection
        .send_request_stream(
            EMsg::ClientPICSProductInfoRequest,
            session_header(state),
            &request,
        )
        .await?;
    let mut responses = Vec::new();

    loop {
        let packet = match tokio::time::timeout(STREAM_TIMEOUT, rx.recv()).await {
            Ok(Some(Ok(packet))) => packet,
            Ok(Some(Err(error))) => {
                connection.end_stream(job_id).await;
                return Err(error);
            }
            Ok(None) => {
                connection.end_stream(job_id).await;
                return Err(Error::Transport(
                    "PICS product-info stream closed".to_owned(),
                ));
            }
            Err(_) => {
                connection.end_stream(job_id).await;
                return Err(Error::Transport(
                    "PICS product-info stream timed out".to_owned(),
                ));
            }
        };

        let response: CMsgClientPicsProductInfoResponse = packet.decode_body()?;
        let response_pending = response.response_pending.unwrap_or(false);
        tracing::debug!(
            response_bytes = packet.body.len(),
            packages = response.packages.len(),
            apps = response.apps.len(),
            response_pending,
            "PICS product-info stream chunk"
        );
        responses.push(response);

        if !response_pending {
            connection.end_stream(job_id).await;
            return Ok(responses);
        }
    }
}

fn session_header(state: &ConnectionState) -> CMsgProtoBufHeader {
    CMsgProtoBufHeader {
        steamid: state.steamid,
        client_sessionid: state.client_session_id,
        ..Default::default()
    }
}

fn normalized_ids<I>(ids: I) -> Vec<u32>
where
    I: IntoIterator<Item = u32>,
{
    let mut ids: Vec<u32> = ids.into_iter().filter(|id| *id != 0).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn parse_package_appids(buffer: &[u8]) -> Option<Vec<u32>> {
    let root = kv::parse_binary_kv(buffer)?;

    let mut appids = Vec::new();
    collect_appids_nodes(&root, &mut appids);
    Some(normalized_ids(appids))
}

fn collect_appids_nodes(node: &KVValue, appids: &mut Vec<u32>) {
    let Some(children) = node.as_nested() else {
        return;
    };
    for (key, value) in children {
        if key.eq_ignore_ascii_case("appids") {
            collect_u32_values(value, appids);
        } else {
            collect_appids_nodes(value, appids);
        }
    }
}

fn collect_u32_values(node: &KVValue, values: &mut Vec<u32>) {
    if let Some(value) = node.as_u32() {
        values.push(value);
    }

    if let Some(children) = node.as_nested() {
        for (_, value) in children {
            collect_u32_values(value, values);
        }
    }
}

fn parse_app_info(appid: u32, buffer: &[u8]) -> Option<AppCatalogInfo> {
    parse_text_app_info(appid, buffer).or_else(|| parse_binary_app_info(appid, buffer))
}

fn hex_prefix(buffer: &[u8], limit: usize) -> String {
    let mut out = String::with_capacity(limit.min(buffer.len()) * 2);
    for byte in buffer.iter().take(limit) {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn kv_header_image(common: &KVValue) -> Option<String> {
    let node = common.get("header_image")?;
    if let Some(path) = node.as_str().filter(|p| !p.is_empty()) {
        return Some(path.to_owned());
    }
    if let Some(path) = node
        .get("english")
        .and_then(|v| v.as_str())
        .filter(|p| !p.is_empty())
    {
        return Some(path.to_owned());
    }
    node.as_nested()?
        .iter()
        .find_map(|(_, child)| child.as_str().filter(|p| !p.is_empty()))
        .map(str::to_owned)
}

fn vdf_header_image(common: &VdfNode) -> Option<String> {
    if let Some(path) = common.get_str("header_image").filter(|p| !p.is_empty()) {
        return Some(path.to_owned());
    }
    let node = common.get_node("header_image")?;
    if let Some(path) = node.get_str("english").filter(|p| !p.is_empty()) {
        return Some(path.to_owned());
    }
    node.values.iter().find_map(|(_, value)| match value {
        VdfValue::Str(path) if !path.is_empty() => Some(path.clone()),
        _ => None,
    })
}

fn parse_binary_app_info(appid: u32, buffer: &[u8]) -> Option<AppCatalogInfo> {
    let root = kv::parse_binary_kv(buffer)?;
    parse_app_info_kv(appid, &root)
}

/// Decode already-fetched appinfo with the same launch/UFS interpretation as
/// the library parser. Callers are responsible for the authenticated fetch.
pub fn parse_app_info_kv(appid: u32, root: &KVValue) -> Option<AppCatalogInfo> {
    let common = root
        .get("appinfo")
        .and_then(|appinfo| appinfo.get("common"))
        .or_else(|| root.get("common"))?;
    let name = common
        .get("name")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let icon = common
        .get("clienticon")
        .or_else(|| common.get("icon"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let header_image = kv_header_image(common);
    let app_type = common
        .get("type")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase());

    let config = root
        .get("appinfo")
        .and_then(|appinfo| appinfo.get("config"))
        .or_else(|| root.get("config"));
    let installdir = config
        .and_then(|config| config.get("installdir"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let launch = config
        .and_then(|config| config.get("launch"))
        .map(launch_entries_from_kv)
        .unwrap_or_default();
    let cloud_config = root
        .get("appinfo")
        .and_then(|appinfo| appinfo.get("ufs"))
        .or_else(|| root.get("ufs"))
        .filter(|ufs| ufs.as_nested().is_some())
        .map(kv_json);
    let extended = root
        .get("appinfo")
        .and_then(|appinfo| appinfo.get("extended"))
        .or_else(|| root.get("extended"));
    let depots = root
        .get("appinfo")
        .and_then(|appinfo| appinfo.get("depots"))
        .or_else(|| root.get("depots"));
    let parent_appid = common
        .get("parent")
        .and_then(KVValue::as_u32)
        .or_else(|| {
            extended
                .and_then(|e| e.get("dlcforappid"))
                .and_then(KVValue::as_u32)
        })
        .filter(|id| *id != 0 && *id != appid);
    let (dlc_appids, dlc_depots) = dlc_links_from_kv(appid, extended, depots);

    Some(AppCatalogInfo {
        appid,
        name: name.to_owned(),
        img_icon_url: icon,
        header_image,
        app_type,
        installdir,
        launch,
        cloud_config,
        parent_appid,
        dlc_appids,
        dlc_depots,
        dlcs: Vec::new(),
    })
}

/// Collect `config/launch` entries from a binary-KV `launch` node (numbered children `0`, `1`, …).
fn launch_entries_from_kv(launch: &KVValue) -> Vec<LaunchEntry> {
    let Some(children) = launch.as_nested() else {
        return Vec::new();
    };
    let mut entries: Vec<_> = children
        .iter()
        .filter_map(|(key, entry)| {
            let id = key.parse::<u32>().ok()?;
            let executable = entry
                .get("executable")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())?
                .to_owned();
            let cfg = entry.get("config");
            let str_field = |node: Option<&KVValue>, key: &str| {
                node.and_then(|node| node.get(key))
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            };
            Some(LaunchEntry {
                id: Some(id),
                executable,
                arguments: str_field(Some(entry), "arguments"),
                workingdir: str_field(Some(entry), "workingdir"),
                launch_type: str_field(Some(entry), "type"),
                oslist: str_field(cfg, "oslist"),
                osarch: str_field(cfg, "osarch"),
                betakey: str_field(cfg, "betakey"),
            })
        })
        .collect();
    entries.sort_by_key(|entry| entry.id);
    entries
}

// UFS originates in KeyValues; normalize typed binary scalars to the string
// representation of text appinfo so consumers do not depend on the transport.
fn kv_json(value: &KVValue) -> serde_json::Value {
    match value {
        KVValue::Nested(children) => children
            .iter()
            .map(|(key, value)| (key.clone(), kv_json(value)))
            .collect(),
        KVValue::Str(value) => serde_json::Value::String(value.clone()),
        KVValue::Int(value) => serde_json::Value::String(value.to_string()),
        KVValue::Uint64(value) => serde_json::Value::String(value.to_string()),
        KVValue::Other => serde_json::Value::Null,
    }
}

fn vdf_json(node: &VdfNode) -> serde_json::Value {
    node.values
        .iter()
        .map(|(key, value)| {
            let value = match value {
                VdfValue::Node(node) => vdf_json(node),
                VdfValue::Str(value) => serde_json::Value::String(value.clone()),
            };
            (key.clone(), value)
        })
        .collect()
}

fn parse_text_app_info(appid: u32, buffer: &[u8]) -> Option<AppCatalogInfo> {
    let text = std::str::from_utf8(buffer)
        .ok()?
        .trim_matches(char::from(0));
    let root = parse_vdf(text)?;
    let common = root
        .get_node("appinfo")
        .and_then(|appinfo| appinfo.get_node("common"))
        .or_else(|| root.get_node("common"))?;
    let name = common.get_str("name").unwrap_or_default();
    let icon = common
        .get_str("clienticon")
        .or_else(|| common.get_str("icon"))
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let header_image = vdf_header_image(common);
    let app_type = common
        .get_str("type")
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase());

    let config = root
        .get_node("appinfo")
        .and_then(|appinfo| appinfo.get_node("config"))
        .or_else(|| root.get_node("config"));
    let installdir = config
        .and_then(|config| config.get_str("installdir"))
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let launch = config
        .and_then(|config| config.get_node("launch"))
        .map(launch_entries_from_vdf)
        .unwrap_or_default();
    let cloud_config = root
        .get_node("appinfo")
        .and_then(|appinfo| appinfo.get_node("ufs"))
        .or_else(|| root.get_node("ufs"))
        .map(vdf_json);
    let extended = root
        .get_node("appinfo")
        .and_then(|appinfo| appinfo.get_node("extended"))
        .or_else(|| root.get_node("extended"));
    let depots = root
        .get_node("appinfo")
        .and_then(|appinfo| appinfo.get_node("depots"))
        .or_else(|| root.get_node("depots"));
    let parent_appid = common
        .get_str("parent")
        .and_then(|s| s.parse::<u32>().ok())
        .or_else(|| {
            extended
                .and_then(|e| e.get_str("dlcforappid"))
                .and_then(|s| s.parse::<u32>().ok())
        })
        .filter(|id| *id != 0 && *id != appid);
    let (dlc_appids, dlc_depots) = dlc_links_from_vdf(appid, extended, depots);

    Some(AppCatalogInfo {
        appid,
        name: name.to_owned(),
        img_icon_url: icon,
        header_image,
        app_type,
        installdir,
        launch,
        cloud_config,
        parent_appid,
        dlc_appids,
        dlc_depots,
        dlcs: Vec::new(),
    })
}

/// Collect `config/launch` entries from a text-VDF `launch` node (numbered child nodes).
fn launch_entries_from_vdf(launch: &VdfNode) -> Vec<LaunchEntry> {
    let mut entries: Vec<_> = launch
        .values
        .iter()
        .filter_map(|(key, value)| match value {
            VdfValue::Node(entry) => {
                let id = key.parse::<u32>().ok()?;
                let executable = entry
                    .get_str("executable")
                    .filter(|value| !value.is_empty())?
                    .to_owned();
                let cfg = entry.get_node("config");
                let str_field = |node: Option<&VdfNode>, key: &str| {
                    node.and_then(|node| node.get_str(key))
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                Some(LaunchEntry {
                    id: Some(id),
                    executable,
                    arguments: str_field(Some(entry), "arguments"),
                    workingdir: str_field(Some(entry), "workingdir"),
                    launch_type: str_field(Some(entry), "type"),
                    oslist: str_field(cfg, "oslist"),
                    osarch: str_field(cfg, "osarch"),
                    betakey: str_field(cfg, "betakey"),
                })
            }
            VdfValue::Str(_) => None,
        })
        .collect();
    entries.sort_by_key(|entry| entry.id);
    entries
}

fn parse_dlc_list(raw: Option<&str>, parent_appid: u32, out: &mut Vec<u32>) {
    let Some(raw) = raw else { return };
    for part in raw.split(',') {
        if let Ok(id) = part.trim().parse::<u32>()
            && id != 0
            && id != parent_appid
        {
            out.push(id);
        }
    }
}

fn finalize_dlc_links(
    mut dlc_appids: Vec<u32>,
    mut dlc_depots: Vec<(u32, u32)>,
) -> (Vec<u32>, Vec<(u32, u32)>) {
    dlc_appids.sort_unstable();
    dlc_appids.dedup();
    dlc_depots.sort_unstable();
    dlc_depots.dedup();
    (dlc_appids, dlc_depots)
}

fn dlc_links_from_kv(
    appid: u32,
    extended: Option<&KVValue>,
    depots: Option<&KVValue>,
) -> (Vec<u32>, Vec<(u32, u32)>) {
    let mut dlc_appids = Vec::new();
    let mut dlc_depots = Vec::new();
    parse_dlc_list(
        extended
            .and_then(|e| e.get("listofdlc"))
            .and_then(KVValue::as_str),
        appid,
        &mut dlc_appids,
    );
    if let Some(children) = depots.and_then(KVValue::as_nested) {
        for (key, depot) in children {
            let Ok(depot_id) = key.parse::<u32>() else {
                continue;
            };
            if let Some(dlc_appid) = depot.get("dlcappid").and_then(KVValue::as_u32)
                && dlc_appid != 0
                && dlc_appid != appid
            {
                dlc_appids.push(dlc_appid);
                dlc_depots.push((depot_id, dlc_appid));
            }
        }
    }
    finalize_dlc_links(dlc_appids, dlc_depots)
}

fn dlc_links_from_vdf(
    appid: u32,
    extended: Option<&VdfNode>,
    depots: Option<&VdfNode>,
) -> (Vec<u32>, Vec<(u32, u32)>) {
    let mut dlc_appids = Vec::new();
    let mut dlc_depots = Vec::new();
    parse_dlc_list(
        extended.and_then(|e| e.get_str("listofdlc")),
        appid,
        &mut dlc_appids,
    );
    if let Some(depots) = depots {
        for (key, value) in &depots.values {
            let Ok(depot_id) = key.parse::<u32>() else {
                continue;
            };
            let VdfValue::Node(depot) = value else {
                continue;
            };
            if let Some(dlc_appid) = depot
                .get_str("dlcappid")
                .and_then(|s| s.parse::<u32>().ok())
                && dlc_appid != 0
                && dlc_appid != appid
            {
                dlc_appids.push(dlc_appid);
                dlc_depots.push((depot_id, dlc_appid));
            }
        }
    }
    finalize_dlc_links(dlc_appids, dlc_depots)
}

fn attach_owned_dlcs(apps: &mut [AppCatalogInfo]) {
    let dlcs: HashMap<u32, (String, Option<String>, Option<u32>)> = apps
        .iter()
        .filter(|app| app.app_type.as_deref() == Some("dlc"))
        .map(|app| {
            (
                app.appid,
                (app.name.clone(), app.header_image.clone(), app.parent_appid),
            )
        })
        .collect();
    if dlcs.is_empty() {
        return;
    }
    for app in apps.iter_mut() {
        if !is_library_entry(app) {
            continue;
        }
        let mut owned_ids: Vec<u32> = app
            .dlc_appids
            .iter()
            .copied()
            .filter(|id| dlcs.contains_key(id))
            .collect();
        for (&dlc_id, (_, _, parent)) in &dlcs {
            if *parent == Some(app.appid) {
                owned_ids.push(dlc_id);
            }
        }
        owned_ids.sort_unstable();
        owned_ids.dedup();
        app.dlcs = owned_ids
            .into_iter()
            .filter_map(|dlc_id| {
                let (name, header_image, _) = dlcs.get(&dlc_id)?;
                if name.is_empty() {
                    return None;
                }
                let mut depot_ids: Vec<u32> = app
                    .dlc_depots
                    .iter()
                    .filter(|(_, owner)| *owner == dlc_id)
                    .map(|(depot_id, _)| *depot_id)
                    .collect();
                depot_ids.sort_unstable();
                depot_ids.dedup();
                Some(ProtocolDlc {
                    appid: dlc_id,
                    name: name.clone(),
                    header_image: header_image.clone(),
                    depot_ids,
                })
            })
            .collect();
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct VdfNode {
    values: Vec<(String, VdfValue)>,
}

impl VdfNode {
    fn get_node(&self, key: &str) -> Option<&VdfNode> {
        self.values.iter().find_map(|(k, value)| {
            if k.eq_ignore_ascii_case(key)
                && let VdfValue::Node(node) = value
            {
                return Some(node);
            }
            None
        })
    }

    fn get_str(&self, key: &str) -> Option<&str> {
        self.values.iter().find_map(|(k, value)| {
            if k.eq_ignore_ascii_case(key)
                && let VdfValue::Str(s) = value
            {
                return Some(s.as_str());
            }
            None
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VdfValue {
    Node(VdfNode),
    Str(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VdfToken {
    Str(String),
    Open,
    Close,
}

struct VdfLexer<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> VdfLexer<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input: input.as_bytes(),
            pos: 0,
        }
    }

    fn next_token(&mut self) -> Option<VdfToken> {
        self.skip_ws_and_comments();
        let byte = *self.input.get(self.pos)?;
        match byte {
            b'{' => {
                self.pos += 1;
                Some(VdfToken::Open)
            }
            b'}' => {
                self.pos += 1;
                Some(VdfToken::Close)
            }
            b'"' => self.read_quoted_string().map(VdfToken::Str),
            _ => self.read_bare_string().map(VdfToken::Str),
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while self
                .input
                .get(self.pos)
                .is_some_and(|byte| byte.is_ascii_whitespace())
            {
                self.pos += 1;
            }

            if self.input.get(self.pos..self.pos + 2) == Some(b"//") {
                self.pos += 2;
                while self.input.get(self.pos).is_some_and(|byte| *byte != b'\n') {
                    self.pos += 1;
                }
                continue;
            }

            break;
        }
    }

    fn read_quoted_string(&mut self) -> Option<String> {
        self.pos += 1;
        let mut out = Vec::new();
        while let Some(byte) = self.input.get(self.pos).copied() {
            self.pos += 1;
            match byte {
                b'"' => return Some(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
                    let escaped = self.input.get(self.pos).copied()?;
                    self.pos += 1;
                    out.push(match escaped {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        b'\\' => b'\\',
                        b'"' => b'"',
                        other => other,
                    });
                }
                other => out.push(other),
            }
        }
        None
    }

    fn read_bare_string(&mut self) -> Option<String> {
        let start = self.pos;
        while self
            .input
            .get(self.pos)
            .is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'{' && *byte != b'}')
        {
            self.pos += 1;
        }
        (self.pos > start).then(|| String::from_utf8_lossy(&self.input[start..self.pos]).into())
    }
}

fn parse_vdf(text: &str) -> Option<VdfNode> {
    let mut lexer = VdfLexer::new(text);
    parse_vdf_node(&mut lexer, false)
}

fn parse_vdf_node(lexer: &mut VdfLexer<'_>, stop_on_close: bool) -> Option<VdfNode> {
    let mut node = VdfNode::default();

    loop {
        let Some(token) = lexer.next_token() else {
            return (!stop_on_close).then_some(node);
        };
        match token {
            VdfToken::Close if stop_on_close => return Some(node),
            VdfToken::Close => return None,
            VdfToken::Open => return None,
            VdfToken::Str(key) => match lexer.next_token()? {
                VdfToken::Open => {
                    let child = parse_vdf_node(lexer, true)?;
                    node.values.push((key, VdfValue::Node(child)));
                }
                VdfToken::Str(value) => node.values.push((key, VdfValue::Str(value))),
                VdfToken::Close => return None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_entries_keep_sparse_ids_in_numeric_order() {
        let app = parse_app_info(
            42,
            br#"
            "appinfo" {
                "common" { "name" "Generic game" }
                "config" { "launch" {
                    "19" { "executable" "second.app" }
                    "2" { "executable" "first.app" }
                    "description" { "executable" "not-an-option.app" }
                    "7" { "description" "No executable" }
                } }
            }
        "#,
        )
        .unwrap();
        assert_eq!(
            app.launch
                .iter()
                .map(|entry| entry.executable.as_str())
                .collect::<Vec<_>>(),
            ["first.app", "second.app"]
        );
        assert_eq!(
            app.launch.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            [Some(2), Some(19)]
        );
    }

    fn binary_fixture(node: &KVValue) -> Vec<u8> {
        fn append(out: &mut Vec<u8>, key: &str, value: &KVValue) {
            out.push(match value {
                KVValue::Nested(_) => 0,
                KVValue::Str(_) => 1,
                KVValue::Int(_) => 2,
                KVValue::Uint64(_) => 7,
                KVValue::Other => panic!("unsupported fixture"),
            });
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            match value {
                KVValue::Nested(children) => {
                    for (key, value) in children {
                        append(out, key, value);
                    }
                    out.push(8);
                }
                KVValue::Str(value) => {
                    out.extend_from_slice(value.as_bytes());
                    out.push(0);
                }
                KVValue::Int(value) => out.extend_from_slice(&value.to_le_bytes()),
                KVValue::Uint64(value) => out.extend_from_slice(&value.to_le_bytes()),
                KVValue::Other => unreachable!(),
            }
        }
        let mut bytes = Vec::new();
        append(&mut bytes, "appinfo", node);
        bytes
    }

    #[test]
    fn text_and_binary_preserve_same_cloud_metadata_and_sparse_launch_ids() {
        let text = br#""appinfo" {
            "common" { "name" "Game" }
            "config" { "launch" {
                "19" { "executable" "other.app" }
                "2" { "executable" "Game.app" "config" { "oslist" "macos" } }
            } }
            "ufs" {
                "quota" "1000" "maxnumfiles" "20"
                "savefiles" { "7" {
                    "root" "MacAppSupport" "path" "Studio/Game/{64BitSteamID}"
                    "pattern" "*.sav" "recursive" "1" "platforms" { "1" "MacOS" }
                } }
                "rootoverrides" { "5" {
                    "root" "WinAppDataRoaming" "os" "MacOS" "oscompare" "="
                    "useinstead" "MacAppSupport" "addpath" "Studio"
                } }
            }
        }"#;
        let vdf = parse_vdf(std::str::from_utf8(text).unwrap()).unwrap();
        fn as_kv(node: &VdfNode) -> KVValue {
            KVValue::Nested(
                node.values
                    .iter()
                    .map(|(key, value)| {
                        let value = match value {
                            VdfValue::Node(node) => as_kv(node),
                            VdfValue::Str(value) if key == "quota" => {
                                KVValue::Uint64(value.parse().unwrap())
                            }
                            VdfValue::Str(value) if key == "maxnumfiles" || key == "recursive" => {
                                KVValue::Int(value.parse().unwrap())
                            }
                            VdfValue::Str(value) => KVValue::Str(value.clone()),
                        };
                        (key.clone(), value)
                    })
                    .collect(),
            )
        }
        let binary = binary_fixture(&as_kv(vdf.get_node("appinfo").unwrap()));
        let text_app = parse_app_info(42, text).unwrap();
        let binary_app = parse_app_info(42, &binary).unwrap();
        let fetched_app = parse_app_info_kv(42, &kv::parse_binary_kv(&binary).unwrap()).unwrap();
        assert_eq!(text_app, binary_app);
        assert_eq!(binary_app, fetched_app);
        assert_eq!(
            binary_app
                .launch
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [Some(2), Some(19)]
        );
        let cloud = binary_app.cloud_config.unwrap();
        assert_eq!(cloud["quota"], "1000");
        assert_eq!(cloud["maxnumfiles"], "20");
        assert_eq!(cloud["savefiles"]["7"]["recursive"], "1");
        assert_eq!(
            cloud["savefiles"]["7"]["path"],
            "Studio/Game/{64BitSteamID}"
        );
        assert_eq!(cloud["savefiles"]["7"]["platforms"]["1"], "MacOS");
        assert_eq!(cloud["rootoverrides"]["5"]["useinstead"], "MacAppSupport");
    }

    fn catalog_app(appid: u32, name: &str, app_type: Option<&str>) -> AppCatalogInfo {
        AppCatalogInfo {
            appid,
            name: name.to_owned(),
            app_type: app_type.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn type_filter_keeps_games_software_tools_and_named_untyped() {
        // Kept: games, software/applications, tools.
        assert!(is_library_entry(&catalog_app(
            1,
            "Elden Ring",
            Some("game")
        )));
        assert!(is_library_entry(&catalog_app(
            2,
            "Wallpaper Engine",
            Some("application")
        )));
        assert!(is_library_entry(&catalog_app(3, "SteamVR", Some("tool"))));
        // Kept: a named app whose type we couldn't resolve (parse miss must not lose a real game).
        assert!(is_library_entry(&catalog_app(4, "Mystery Game", None)));

        // Dropped: DLC/soundtracks/videos/demos/configs.
        assert!(!is_library_entry(&catalog_app(
            5,
            "Shadow of the Erdtree",
            Some("dlc")
        )));
        assert!(!is_library_entry(&catalog_app(
            6,
            "Original Soundtrack",
            Some("music")
        )));
        assert!(!is_library_entry(&catalog_app(
            7,
            "Launch Trailer",
            Some("video")
        )));
        assert!(!is_library_entry(&catalog_app(8, "Playtest", Some("demo"))));
        // Dropped: never-resolved empty row (no type, no name).
        assert!(!is_library_entry(&catalog_app(9, "", None)));
    }

    #[test]
    fn parses_app_type_from_text_common_section() {
        let data = br#"
            "appinfo"
            {
                "common"
                {
                    "name" "Some DLC"
                    "type" "DLC"
                }
            }
        "#;
        let app = parse_app_info(123, data).expect("app info should parse");
        assert_eq!(app.app_type.as_deref(), Some("dlc"));
        assert!(!is_library_entry(&app));
    }

    #[test]
    fn parses_package_appids_from_binary_kv() {
        let data = [
            0x00, 0x00, // root
            0x00, b'a', b'p', b'p', b'i', b'd', b's', 0x00, 0x02, b'0', 0x00, 10, 0, 0, 0, 0x01,
            b'1', 0x00, b'2', b'0', 0x00, 0x08, 0x08,
        ];

        assert_eq!(parse_package_appids(&data).unwrap(), vec![10, 20]);
    }

    #[test]
    fn parses_text_app_common_section() {
        let data = br#"
            "appinfo"
            {
                "common"
                {
                    "name" "Half-Life"
                    "clienticon" "abc123"
                }
            }
        "#;

        let app = parse_app_info(70, data).expect("app info should parse");
        assert_eq!(app.appid, 70);
        assert_eq!(app.name, "Half-Life");
        assert_eq!(app.img_icon_url.as_deref(), Some("abc123"));
    }

    #[test]
    fn parses_utf8_text_app_names() {
        let data = b"\"appinfo\"\n{\n\"common\"\n{\n\"name\" \"ACE COMBAT\xe2\x84\xa27: SKIES UNKNOWN\"\n}\n}\n";

        let app = parse_app_info(502500, data).expect("app info should parse");
        assert_eq!(app.name, "ACE COMBAT\u{2122}7: SKIES UNKNOWN");
    }

    #[test]
    fn parses_installdir_and_launch_from_text_config() {
        let data = br#"
            "appinfo"
            {
                "common" { "name" "Portal" "type" "game" }
                "config"
                {
                    "installdir" "Portal"
                    "launch"
                    {
                        "0"
                        {
                            "executable" "hl2.exe"
                            "arguments" "-game portal"
                            "type" "default"
                            "config" { "oslist" "windows" "osarch" "64" }
                        }
                        "1"
                        {
                            "executable" "hl2_linux"
                            "config" { "oslist" "linux" }
                        }
                    }
                }
            }
        "#;

        let app = parse_app_info(400, data).expect("app info should parse");
        assert_eq!(app.installdir.as_deref(), Some("Portal"));
        assert_eq!(app.launch.len(), 2);
        assert_eq!(app.launch[0].executable, "hl2.exe");
        assert_eq!(app.launch[0].arguments.as_deref(), Some("-game portal"));
        assert_eq!(app.launch[0].launch_type.as_deref(), Some("default"));
        assert_eq!(app.launch[0].oslist.as_deref(), Some("windows"));
        assert_eq!(app.launch[0].osarch.as_deref(), Some("64"));
        assert_eq!(app.launch[1].executable, "hl2_linux");
        assert_eq!(app.launch[1].oslist.as_deref(), Some("linux"));
        // No common.type changes; still a launchable game.
        assert!(is_library_entry(&app));
    }

    #[test]
    fn launch_entries_from_kv_reads_numbered_children() {
        // Mirrors the binary-KV path: a `launch` node with numbered child entries.
        let entry0 = KVValue::Nested(vec![
            (
                "executable".to_owned(),
                KVValue::Str("bin/game.exe".to_owned()),
            ),
            ("workingdir".to_owned(), KVValue::Str("bin".to_owned())),
            (
                "config".to_owned(),
                KVValue::Nested(vec![
                    ("oslist".to_owned(), KVValue::Str("windows".to_owned())),
                    ("osarch".to_owned(), KVValue::Str("64".to_owned())),
                ]),
            ),
        ]);
        // An entry with no executable must be skipped.
        let entry1 = KVValue::Nested(vec![(
            "description".to_owned(),
            KVValue::Str("placeholder".to_owned()),
        )]);
        let launch = KVValue::Nested(vec![("0".to_owned(), entry0), ("1".to_owned(), entry1)]);

        let entries = launch_entries_from_kv(&launch);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].executable, "bin/game.exe");
        assert_eq!(entries[0].workingdir.as_deref(), Some("bin"));
        assert_eq!(entries[0].oslist.as_deref(), Some("windows"));
        assert_eq!(entries[0].osarch.as_deref(), Some("64"));
        assert_eq!(entries[0].arguments, None);
    }
}

//! Tauri shell: exposes the Rust core to the UI as commands and events.
//!
//! Phase 1 status: the tree lives in memory (persistence via core-store is
//! next); SSH and Telnet sessions are real; Serial is next (see
//! docs/roadmap.md).

mod crash;
mod credentials;
mod debuglog;
mod dto;
mod flow;
mod gfx;
mod highlight;
mod import;
mod launch;
mod library;
mod logging;
mod logon;
mod scripting;
mod secrets;
mod sftp;
mod shares;
mod snippets;
mod stage;
mod sync;
mod system;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use library::{now_ms, Library};
use linecard_core_model::{Connection, ConnectionKind, Endpoint, Folder, Settings, SortMode, Tree};
use linecard_core_sync::Hlc;
use linecard_proto::{SerialSettings, Session, SshOptions, TerminalTarget};
use linecard_vault::{SavedCredential, Secret, Vault};
use logging::SessionLog;
use tauri::ipc::{Channel, InvokeBody, InvokeResponseBody, Request};
use tauri::{AppHandle, Emitter, Manager, State};

use dto::{ConnectionDraftDto, DeviceDto, PromptReplyDto, SessionEventDto, SyncStateDto, TreeNodeDto};

struct AppState {
    /// Connections and folders, persisted as an op log (see library.rs).
    lib: Mutex<Library>,
    sessions: Mutex<HashMap<String, Box<dyn Session>>>,
    /// VNC and RDP sessions.
    gfx: Mutex<HashMap<String, Box<dyn linecard_proto::gfx::GfxSession>>>,
    /// SFTP browser tabs.
    sftp: Mutex<HashMap<String, sftp::Slot>>,
    ssh: SshOptions,
    vault: Arc<Vault>,
    /// Where session logs go unless a folder is configured.
    log_dir: std::path::PathBuf,
    /// The profile's data folder (library, LAN sync store).
    data_dir: std::path::PathBuf,
    sync: sync::SyncEngine,
    scripting: scripting::Scripting,
}

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Op ids travel to the UI as "wall.counter@device".
pub(crate) fn encode_op_id(h: &Hlc) -> String {
    format!("{}.{}@{}", h.wall_ms, h.counter, h.device)
}

fn decode_op_id(s: &str) -> Option<Hlc> {
    let (stamp, device) = s.split_once('@')?;
    let (wall, counter) = stamp.split_once('.')?;
    Some(Hlc {
        wall_ms: wall.parse().ok()?,
        counter: counter.parse().ok()?,
        device: device.into(),
    })
}

fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn notify_tree_changed(app: &AppHandle) {
    let _ = app.emit("tree-changed", ());
}

/// First-run content so the app isn't empty.
fn seed_starter(tree: &mut Tree) {
    tree.global.keepalive_secs = Some(30);
    let folder = new_id();
    tree.add_folder(Folder {
        id: folder.clone(),
        name: "Examples".into(),
        parent: None,
        order: 0.0,
        color: None,
        defaults: Settings::default(),
        sort: Default::default(),
    })
    .expect("starter folder");
    tree.add_connection(Connection {
        id: new_id(),
        name: "Telehack (public telnet)".into(),
        folder: Some(folder),
        order: 0.0,
        kind: ConnectionKind::Telnet,
        endpoint: Endpoint::Network {
            host: "telehack.com".into(),
            port: 23,
        },
        overrides: Settings::default(),
        notes: "A public telnet server, handy for checking that sessions work.".into(),
        tags: vec![],
        forwards: vec![],
    })
    .expect("starter connection");
    highlight::seed(tree);
}

/// Run a tree edit through the library (which records it as ops) and tell
/// the UI to refresh.
fn edit<T>(app: &AppHandle, state: &AppState, f: impl FnOnce(&mut Tree) -> CmdResult<T>) -> CmdResult<T> {
    let out = state.lib.lock().map_err(err)?.edit(f)?;
    notify_tree_changed(app);
    state.sync.poke();
    Ok(out)
}

// ---- tree --------------------------------------------------------------------

#[tauri::command]
fn get_tree(state: State<AppState>) -> CmdResult<Vec<TreeNodeDto>> {
    let lib = state.lib.lock().map_err(err)?;
    Ok(dto::tree_dto(lib.tree(), lib.changes(), None))
}

#[tauri::command]
fn move_node(
    app: AppHandle,
    state: State<AppState>,
    id: String,
    parent_id: Option<String>,
    index: usize,
) -> CmdResult<()> {
    edit(&app, &state, |tree| {
        move_in_tree(tree, &id, parent_id.as_deref(), index)
    })
}

/// Set how a folder's children (or the top level's, for `None`) are ordered.
#[tauri::command]
fn set_sort(app: AppHandle, state: State<AppState>, folder_id: Option<String>, mode: SortMode) -> CmdResult<()> {
    edit(&app, &state, |tree| {
        tree.set_sort_mode(folder_id.as_deref(), mode).map_err(err)
    })
}

/// How the top level is ordered (folders carry their own in the tree).
#[tauri::command]
fn get_root_sort(state: State<AppState>) -> CmdResult<SortMode> {
    Ok(state.lib.lock().map_err(err)?.tree().root_sort)
}

/// Move `id` into `parent` at `index`, counted the way the UI shows the
/// folder: its folders, then its connections. In a custom-sorted folder that
/// is where it lands; a name-sorted folder places it by name, and keeps the
/// custom order of what's already there for when it is switched back.
fn move_in_tree(tree: &mut Tree, id: &str, parent: Option<&str>, index: usize) -> CmdResult<()> {
    let is_folder = tree.folder(id).is_ok();
    // The UI's index still counts the dragged item, so moving it down
    // within its own folder lands one place too far without this.
    let (old_parent, old_pos) = if is_folder {
        let p = tree.folder(id).map_err(err)?.parent.clone();
        let pos = tree.child_folders(p.as_deref()).iter().position(|f| f.id == id);
        (p, pos)
    } else {
        let p = tree.connection(id).map_err(err)?.folder.clone();
        let offset = tree.child_folders(p.as_deref()).len();
        let pos = tree
            .child_connections(p.as_deref())
            .iter()
            .position(|c| c.id == id)
            .map(|i| i + offset);
        (p, pos)
    };
    let index = match old_pos {
        Some(old) if old_parent.as_deref() == parent && old < index => index - 1,
        _ => index,
    };
    if is_folder {
        tree.move_folder(id, parent).map_err(err)?;
    } else {
        tree.move_connection(id, parent).map_err(err)?;
    }
    if tree.sort_mode(parent) == SortMode::Name {
        // Position comes from the name; arriving from elsewhere goes
        // last in the folder's custom order.
        if old_parent.as_deref() != parent {
            if is_folder {
                let order = next_order(
                    tree.child_folders(parent)
                        .iter()
                        .filter(|f| f.id != id)
                        .map(|f| f.order),
                );
                tree.folder_mut(id).map_err(err)?.order = order;
            } else {
                let order = next_order(
                    tree.child_connections(parent)
                        .iter()
                        .filter(|c| c.id != id)
                        .map(|c| c.order),
                );
                tree.connection_mut(id).map_err(err)?.order = order;
            }
        }
        return Ok(());
    }
    // Renumber siblings of the same type so `index` is respected.
    let mut siblings: Vec<String> = if is_folder {
        tree.child_folders(parent).iter().map(|f| f.id.clone()).collect()
    } else {
        tree.child_connections(parent).iter().map(|c| c.id.clone()).collect()
    };
    siblings.retain(|s| s != id);
    // The UI index counts folders before connections.
    let offset = if is_folder { 0 } else { tree.child_folders(parent).len() };
    siblings.insert(index.saturating_sub(offset).min(siblings.len()), id.to_string());
    for (i, sid) in siblings.iter().enumerate() {
        if is_folder {
            tree.folder_mut(sid).map_err(err)?.order = i as f64;
        } else {
            tree.connection_mut(sid).map_err(err)?.order = i as f64;
        }
    }
    Ok(())
}

/// Sort key that places a new item after its siblings.
fn next_order(orders: impl Iterator<Item = f64>) -> f64 {
    orders.fold(-1.0, f64::max) + 1.0
}

#[tauri::command]
fn create_folder(app: AppHandle, state: State<AppState>, parent_id: Option<String>, name: String) -> CmdResult<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Folder name is required".into());
    }
    edit(&app, &state, |tree| {
        let order = next_order(tree.child_folders(parent_id.as_deref()).iter().map(|f| f.order));
        let id = new_id();
        tree.add_folder(Folder {
            id: id.clone(),
            name: name.into(),
            parent: parent_id,
            order,
            color: None,
            defaults: Settings::default(),
            sort: Default::default(),
        })
        .map_err(err)?;
        Ok(id)
    })
}

#[tauri::command]
fn get_connection(state: State<AppState>, id: String) -> CmdResult<ConnectionDraftDto> {
    let lib = state.lib.lock().map_err(err)?;
    Ok(lib.tree().connection(&id).map_err(err)?.into())
}

/// What a connection in `folder_id` gets when it doesn't set a value itself,
/// and where each value comes from ("/DC1/Spine" or "Settings").
#[tauri::command]
fn inherited_settings(state: State<AppState>, folder_id: Option<String>) -> CmdResult<dto::InheritedDto> {
    let lib = state.lib.lock().map_err(err)?;
    let mut tree = lib.tree().clone();
    // Resolve a throwaway connection placed in that folder, with no overrides.
    let probe = "__inherited_probe__".to_string();
    tree.add_connection(Connection {
        id: probe.clone(),
        name: String::new(),
        folder: folder_id.filter(|f| tree.folder(f).is_ok()),
        order: 0.0,
        kind: ConnectionKind::Ssh,
        endpoint: Endpoint::network(ConnectionKind::Ssh, ""),
        overrides: Settings::default(),
        notes: String::new(),
        tags: vec![],
        forwards: vec![],
    })
    .map_err(err)?;
    let r = tree.resolve(&probe).map_err(err)?;
    let from = |field: &str| match r.source_of(field) {
        Some(linecard_core_model::Source::Folder(id)) => tree.path(Some(id)).unwrap_or_default(),
        _ => "Settings".to_string(),
    };
    let item = |field: &str, value: Option<String>| {
        value.map(|value| dto::InheritedValue {
            value,
            from: from(field),
        })
    };
    Ok(dto::InheritedDto {
        username: item("username", r.settings.username.clone()),
        tab_color: item("tab_color", r.settings.tab_color.clone()),
        jump_host: item(
            "jump_host",
            r.settings
                .jump_host
                .as_deref()
                .and_then(|id| tree.connection(id).ok())
                .map(|c| c.name.clone()),
        ),
        log: item(
            "log_enabled",
            r.settings.log_enabled.map(|b| if b { "on" } else { "off" }.to_string()),
        ),
        highlight: item(
            "highlight_rules",
            r.settings
                .highlight_rules
                .as_deref()
                .and_then(|id| tree.highlight_profiles.get(id))
                .map(|p| p.name.clone()),
        )
        .or_else(|| {
            let id = highlight::default_id(&tree)?;
            Some(dto::InheritedValue {
                value: tree.highlight_profiles.get(&id)?.name.clone(),
                from: "Settings".into(),
            })
        }),
        credential: item(
            "credential_id",
            r.settings
                .credential_id
                .as_deref()
                .and_then(|id| tree.credentials.get(id))
                .map(|c| c.name.clone()),
        ),
        logon_actions: item(
            "logon_actions",
            r.settings
                .logon_actions
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(|steps| {
                    steps
                        .iter()
                        .map(|s| match &s.password_of {
                            Some(id) => tree
                                .credentials
                                .get(id)
                                .map_or("a password".to_string(), |c| format!("{}'s password", c.name)),
                            None => s.send.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                }),
        ),
        scrollback: item("scrollback_lines", r.settings.scrollback_lines.map(|n| n.to_string())).or_else(|| {
            Some(dto::InheritedValue {
                value: dto::SCROLLBACK_DEFAULT.to_string(),
                from: "Settings".into(),
            })
        }),
    })
}

/// A folder's own defaults (what its folders and connections inherit).
#[tauri::command]
fn get_folder_settings(state: State<AppState>, id: String) -> CmdResult<dto::FolderSettingsDto> {
    let lib = state.lib.lock().map_err(err)?;
    let f = lib.tree().folder(&id).map_err(err)?;
    Ok(dto::FolderSettingsDto::from(&f.defaults))
}

#[tauri::command]
fn save_folder_settings(
    app: AppHandle,
    state: State<AppState>,
    id: String,
    settings: dto::FolderSettingsDto,
) -> CmdResult<()> {
    edit(&app, &state, |tree| {
        let f = tree.folder_mut(&id).map_err(err)?;
        settings.apply_to(&mut f.defaults);
        Ok(())
    })
}

/// Create (`draft.id` is None) or update a connection. Returns its id.
#[tauri::command]
fn save_connection(app: AppHandle, state: State<AppState>, draft: ConnectionDraftDto) -> CmdResult<String> {
    edit(&app, &state, |tree| match &draft.id {
        Some(id) => {
            draft.apply_to(tree.connection_mut(id).map_err(err)?)?;
            Ok(id.clone())
        }
        None => {
            let folder = draft.folder_id.as_deref();
            let mut conn = Connection {
                id: new_id(),
                name: String::new(),
                folder: draft.folder_id.clone(),
                order: next_order(tree.child_connections(folder).iter().map(|c| c.order)),
                kind: draft.kind,
                endpoint: Endpoint::network(draft.kind, ""),
                overrides: Settings::default(),
                notes: String::new(),
                tags: vec![],
                forwards: vec![],
            };
            draft.apply_to(&mut conn)?;
            let id = conn.id.clone();
            tree.add_connection(conn).map_err(err)?;
            Ok(id)
        }
    })
}

#[tauri::command]
fn rename_node(app: AppHandle, state: State<AppState>, id: String, name: String) -> CmdResult<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Name is required".into());
    }
    edit(&app, &state, |tree| {
        match tree.folder_mut(&id) {
            Ok(f) => f.name = name.into(),
            Err(_) => tree.connection_mut(&id).map_err(err)?.name = name.into(),
        }
        Ok(())
    })
}

/// Delete a connection, or a folder with everything in it.
#[tauri::command]
fn delete_node(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<()> {
    edit(&app, &state, |tree| {
        if tree.folder(&id).is_ok() {
            tree.remove_folder(&id).map_err(err)?;
        } else {
            tree.remove_connection(&id).map_err(err)?;
        }
        Ok(())
    })
}

/// Copy a connection, placed right after the original. Returns the copy's id.
#[tauri::command]
fn duplicate_connection(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<String> {
    edit(&app, &state, |tree| {
        let mut copy = tree.connection(&id).map_err(err)?.clone();
        copy.id = new_id();
        copy.name = format!("{} (copy)", copy.name);
        copy.order += 0.5;
        let copy_id = copy.id.clone();
        tree.add_connection(copy).map_err(err)?;
        Ok(copy_id)
    })
}

// ---- change tracking -------------------------------------------------------

#[tauri::command]
fn ack_change(app: AppHandle, state: State<AppState>, object_id: String) -> CmdResult<()> {
    state.lib.lock().map_err(err)?.changes_mut().ack(&object_id);
    notify_tree_changed(&app);
    Ok(())
}

#[tauri::command]
fn ack_all(app: AppHandle, state: State<AppState>) -> CmdResult<()> {
    state.lib.lock().map_err(err)?.changes_mut().ack_all();
    notify_tree_changed(&app);
    Ok(())
}

/// Undo one change with a new op (which syncs, and can itself be reverted).
#[tauri::command]
fn revert_op(app: AppHandle, state: State<AppState>, op_id: String) -> CmdResult<()> {
    let id = decode_op_id(&op_id).ok_or("bad op id")?;
    state.lib.lock().map_err(err)?.revert(&id)?;
    notify_tree_changed(&app);
    Ok(())
}

// ---- preferences -------------------------------------------------------------

const PREFERENCES_KEY: &str = "preferences";

/// This device's UI preferences as the UI stored them (defaults live in the
/// UI), or null on first run.
#[tauri::command]
fn get_preferences(state: State<AppState>) -> CmdResult<Option<serde_json::Value>> {
    let raw = state.lib.lock().map_err(err)?.local_setting(PREFERENCES_KEY)?;
    Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
}

#[tauri::command]
fn set_preferences(state: State<AppState>, preferences: serde_json::Value) -> CmdResult<()> {
    state
        .lib
        .lock()
        .map_err(err)?
        .set_local_setting(PREFERENCES_KEY, &preferences.to_string())
}

// ---- import ----------------------------------------------------------------

#[tauri::command]
fn import_sources() -> Vec<import::ImportSourceDto> {
    import::sources()
}

/// What an import would add, without changing anything.
#[tauri::command]
async fn import_preview(source: String, path: Option<String>) -> CmdResult<import::ImportPreviewDto> {
    tauri::async_runtime::spawn_blocking(move || import::load(&source, path.as_deref()).map(|i| import::preview(&i)))
        .await
        .map_err(err)?
}

/// Import into a new top-level folder; returns its id.
#[tauri::command]
fn import_apply(app: AppHandle, state: State<AppState>, source: String, path: Option<String>) -> CmdResult<String> {
    let data = import::load(&source, path.as_deref())?;
    edit(&app, &state, |tree| import::apply(tree, &data, new_id))
}

// ---- session logging defaults ----------------------------------------------------

/// The app-wide logging defaults (folders and connections can override them).
#[tauri::command]
fn get_logging(state: State<AppState>) -> CmdResult<dto::LoggingDto> {
    let lib = state.lib.lock().map_err(err)?;
    let g = &lib.tree().global;
    Ok(dto::LoggingDto {
        enabled: g.log_enabled == Some(true),
        folder: g.log_path_template.clone(),
        timestamps: g.log_timestamps == Some(true),
        default_folder: Some(state.log_dir.display().to_string()),
    })
}

#[tauri::command]
fn set_logging(app: AppHandle, state: State<AppState>, logging: dto::LoggingDto) -> CmdResult<()> {
    edit(&app, &state, |tree| {
        tree.global.log_enabled = Some(logging.enabled);
        tree.global.log_timestamps = Some(logging.timestamps);
        tree.global.log_path_template = logging.folder.map(|f| f.trim().to_string()).filter(|f| !f.is_empty());
        Ok(())
    })
}

// ---- scrollback --------------------------------------------------------------

/// The app-wide scrollback default (folders and connections can override it).
#[tauri::command]
fn get_scrollback(state: State<AppState>) -> CmdResult<u32> {
    let lib = state.lib.lock().map_err(err)?;
    Ok(lib.tree().global.scrollback_lines.unwrap_or(dto::SCROLLBACK_DEFAULT))
}

#[tauri::command]
fn set_scrollback(app: AppHandle, state: State<AppState>, lines: u32) -> CmdResult<()> {
    edit(&app, &state, |tree| {
        tree.global.scrollback_lines = Some(dto::clamp_scrollback(lines));
        Ok(())
    })
}

/// Lines of scrollback a terminal keeps: its connection's setting (or its
/// folder's), else the app-wide default. Quick connects and local shells,
/// which aren't saved connections, use the app-wide default.
#[tauri::command]
fn effective_scrollback(state: State<AppState>, connection_id: Option<String>) -> CmdResult<u32> {
    let lib = state.lib.lock().map_err(err)?;
    Ok(scrollback_for(lib.tree(), connection_id.as_deref()))
}

fn scrollback_for(tree: &Tree, connection_id: Option<&str>) -> u32 {
    let lines = connection_id
        .and_then(|id| tree.resolve(id).ok())
        .and_then(|r| r.settings.scrollback_lines)
        .or(tree.global.scrollback_lines)
        .unwrap_or(dto::SCROLLBACK_DEFAULT);
    dto::clamp_scrollback(lines)
}

// ---- saved passwords ---------------------------------------------------------

/// What's saved in the keychain (labels only, never secrets).
#[tauri::command]
fn list_saved_passwords(state: State<AppState>) -> Vec<SavedCredential> {
    state.vault.list()
}

#[tauri::command]
fn forget_saved_password(app: AppHandle, state: State<AppState>, key: String) -> CmdResult<()> {
    state.vault.forget(&key).map_err(err)?;
    secrets::after_local_forget(&app, &key);
    Ok(())
}

/// Where a connection's saved password lives: the keychain slot and the
/// label Settings shows. SSH and RDP slots include the user name; VNC has none.
fn password_slot(tree: &Tree, id: &str, user: Option<&str>) -> CmdResult<(String, String)> {
    let c = tree.connection(id).map_err(err)?;
    let t = network_target(tree, id, 0)?;
    let user = user
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(String::from)
        .or(t.username.clone());
    let need_user = || user.clone().ok_or_else(|| "enter a user name".to_string());
    let (slot, label) = match c.kind {
        ConnectionKind::Ssh => (
            format!("ssh:{}@{}:{}", need_user()?, t.host, t.port),
            format!("{}@{}", need_user()?, t.host),
        ),
        ConnectionKind::Rdp => (
            format!("rdp:{}@{}:{}", need_user()?, t.host, t.port),
            format!("{}@{} (RDP)", need_user()?, t.host),
        ),
        ConnectionKind::Vnc => (format!("vnc:{}:{}", t.host, t.port), format!("VNC {}", t.host)),
        other => return Err(format!("{other:?} connections don't use saved passwords")),
    };
    // A shared credential (set on a folder) pools the password.
    Ok((t.credential_key.unwrap_or(slot), label))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PasswordTargetDto {
    /// The user name the connection logs in as, if it has one.
    user: Option<String>,
    /// Whether a user name is part of the saved password's identity.
    needs_user: bool,
    /// A password is already saved for it.
    saved: bool,
}

#[tauri::command]
fn password_target(state: State<AppState>, connection_id: String) -> CmdResult<PasswordTargetDto> {
    let lib = state.lib.lock().map_err(err)?;
    let tree = lib.tree();
    let kind = tree.connection(&connection_id).map_err(err)?.kind;
    let user = network_target(tree, &connection_id, 0)?.username;
    let needs_user = matches!(kind, ConnectionKind::Ssh | ConnectionKind::Rdp);
    let saved = password_slot(tree, &connection_id, None)
        .ok()
        .and_then(|(slot, _)| state.vault.get(&slot))
        .is_some();
    Ok(PasswordTargetDto {
        user,
        needs_user,
        saved,
    })
}

/// Save a password for a connection without logging in first.
#[tauri::command]
fn set_connection_password(
    state: State<AppState>,
    connection_id: String,
    user: Option<String>,
    password: String,
) -> CmdResult<()> {
    if password.is_empty() {
        return Err("enter a password".into());
    }
    let (slot, label) = {
        let lib = state.lib.lock().map_err(err)?;
        password_slot(lib.tree(), &connection_id, user.as_deref())?
    };
    let creds = state.ssh.credentials.as_ref().ok_or("passwords can't be saved here")?;
    creds.save_password(&slot, &label, &password);
    Ok(())
}

// ---- debug log -----------------------------------------------------------------

/// The debug log's text, for "Copy debug log".
#[tauri::command]
fn debug_log_text() -> String {
    debuglog::read()
}

/// Show the debug log's folder in the file manager.
#[tauri::command]
fn open_debug_log_folder() -> CmdResult<()> {
    let path = debuglog::path().ok_or("no debug log yet")?;
    if !path.exists() {
        std::fs::write(&path, "").map_err(err)?;
    }
    tauri_plugin_opener::reveal_item_in_dir(path).map_err(err)
}

/// Errors the UI notices itself (update checks), recorded with the rest.
#[tauri::command]
fn log_debug(area: String, message: String) {
    debuglog::write(
        &area.chars().take(16).collect::<String>(),
        &message.chars().take(500).collect::<String>(),
    );
}

// ---- devices & sync ----------------------------------------------------------

#[tauri::command]
fn get_devices(app: AppHandle, state: State<AppState>) -> CmdResult<Vec<DeviceDto>> {
    let device = state.lib.lock().map_err(err)?.device().to_string();
    Ok(vec![DeviceDto {
        id: device,
        name: std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "This computer".into()),
        os: std::env::consts::OS.into(),
        app_version: app.package_info().version.to_string(),
        protocol_version: linecard_core_sync::SYNC_PROTOCOL_VERSION,
        last_seen: now_ms(),
        transport: sync::SyncEngine::config(&app).map(|c| c.transport).unwrap_or_default(),
        pending_ops: sync::unpushed(&app).unwrap_or(0) as u32,
        is_this_device: true,
    }]
    .into_iter()
    .chain(sync::SyncEngine::devices(&app))
    .collect())
}

#[tauri::command]
fn get_sync_state(state: State<AppState>) -> SyncStateDto {
    state.sync.status()
}

#[tauri::command]
fn get_sync_config(app: AppHandle) -> Option<sync::SyncConfig> {
    sync::SyncEngine::config(&app)
}

/// Create a sync group (no phrase) or join one; returns the phrase.
#[tauri::command]
async fn sync_setup(
    app: AppHandle,
    transport: String,
    location: String,
    phrase: Option<String>,
    account: Option<String>,
) -> CmdResult<String> {
    sync::SyncEngine::setup(&app, sync::SyncConfig { transport, location }, phrase, account).await
}

#[tauri::command]
fn sync_phrase(app: AppHandle) -> Option<String> {
    sync::SyncEngine::phrase(&app)
}

/// New phrase for the group (removing a computer, or a leaked phrase).
#[tauri::command]
async fn sync_rotate(app: AppHandle) -> CmdResult<String> {
    sync::SyncEngine::rotate(&app).await
}

#[tauri::command]
fn sync_now(state: State<AppState>) {
    state.sync.poke();
}

#[tauri::command]
fn sync_disable(app: AppHandle) -> CmdResult<()> {
    sync::SyncEngine::disable(&app)
}

// ---- sessions ----------------------------------------------------------------

/// Quick-connect endpoint: `[user@]host[:port]`, with `[v6addr]:port` for IPv6.
fn parse_endpoint(endpoint: &str, kind: ConnectionKind) -> Option<(Option<String>, String, u16)> {
    let (user, rest) = match endpoint.rsplit_once('@') {
        Some((u, r)) if !u.is_empty() => (Some(u.to_string()), r),
        _ => (None, endpoint),
    };
    let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
        let (h, tail) = v6.split_once(']')?;
        (h, tail.strip_prefix(':'))
    } else if rest.matches(':').count() == 1 {
        let (h, p) = rest.split_once(':')?;
        (h, Some(p))
    } else {
        (rest, None) // bare hostname, or a bare IPv6 address
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        Some(p) => p.parse().ok()?,
        None => kind.default_port()?,
    };
    Some((user, host.to_string(), port))
}

/// DocumentsLinecard Logs (falls back to the app data folder).
fn default_log_dir(app: &AppHandle) -> std::path::PathBuf {
    app.path()
        .document_dir()
        .or_else(|_| app.path().app_data_dir())
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("Linecard Logs")
}

/// Saved passwords for the SSH driver, kept in the OS keychain.
/// Saved passwords for SSH logins; with password sync on, a new one also
/// goes to the synced vault.
struct VaultCredentials(Arc<Vault>, AppHandle);

impl std::fmt::Debug for VaultCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VaultCredentials")
    }
}

impl linecard_proto::Credentials for VaultCredentials {
    fn password(&self, key: &str) -> Option<String> {
        self.0.get(key).map(|s| s.expose().to_string())
    }
    fn save_password(&self, key: &str, label: &str, password: &str) {
        // A failed save only means the user is asked again next time.
        if self.0.save(key, label, Secret::new(password)).is_ok() {
            secrets::after_local_save(&self.1, key, label, password);
        }
    }
}

/// Where SSH keeps keys and trusted hosts. Linecard writes its own
/// known_hosts and only reads the user's OpenSSH one.
fn ssh_options(app: &AppHandle, vault: Arc<Vault>) -> SshOptions {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(std::path::PathBuf::from);
    let dot_ssh = home.map(|h| h.join(".ssh"));
    let data = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("linecard"));
    SshOptions {
        credentials: Some(Arc::new(VaultCredentials(vault, app.clone()))),
        known_hosts: data.join("known_hosts"),
        extra_known_hosts: dot_ssh.iter().map(|d| d.join("known_hosts")).collect(),
        identity_files: dot_ssh
            .iter()
            .flat_map(|d| ["id_ed25519", "id_ecdsa", "id_rsa"].map(|f| d.join(f)))
            .collect(),
        use_agent: true,
    }
}

/// Quick-connect serial: "COM3", "COM3 115200", "/dev/ttyUSB0 9600" (8N1).
fn parse_serial(endpoint: &str) -> Option<SerialSettings> {
    let mut parts = endpoint.split_whitespace();
    let mut s = SerialSettings::console(parts.next()?);
    if let Some(baud) = parts.next() {
        s.baud = baud.parse().ok()?;
    }
    Some(s)
}

/// Ports present now, for the connection editor.
#[tauri::command]
fn list_serial_ports() -> Vec<dto::SerialPortDto> {
    linecard_proto::serial::list_ports()
        .into_iter()
        .map(|p| dto::SerialPortDto {
            name: p.name,
            description: p.description,
        })
        .collect()
}

/// Start an XMODEM/YMODEM transfer on a serial session.
#[tauri::command]
fn session_transfer(
    state: State<AppState>,
    session_id: String,
    send: bool,
    protocol: String,
    path: String,
) -> CmdResult<()> {
    use linecard_proto::xmodem::Protocol;
    let protocol = match protocol.as_str() {
        "xmodem" => Protocol::Xmodem,
        "xmodem1k" => Protocol::Xmodem1k,
        "ymodem" => Protocol::Ymodem,
        other => return Err(format!("unknown protocol {other}")),
    };
    let path = std::path::PathBuf::from(path);
    let req = if send {
        linecard_proto::TransferRequest::Send { path, protocol }
    } else {
        linecard_proto::TransferRequest::Receive { path, protocol }
    };
    let mut sessions = state.sessions.lock().map_err(err)?;
    let s = sessions.get_mut(&session_id).ok_or("session closed")?;
    s.start_transfer(req).map_err(err)
}

/// Answer a ZMODEM offer: the file to send (the server ran `rz`), the folder
/// to save into (it ran `sz`), or nothing to decline.
#[tauri::command]
fn session_zmodem(state: State<AppState>, session_id: String, path: Option<String>) -> CmdResult<()> {
    let mut sessions = state.sessions.lock().map_err(err)?;
    let s = sessions.get_mut(&session_id).ok_or("session closed")?;
    s.start_transfer(linecard_proto::TransferRequest::Zmodem {
        path: path.filter(|p| !p.is_empty()).map(std::path::PathBuf::from),
    })
    .map_err(err)
}

#[tauri::command]
fn session_cancel_transfer(state: State<AppState>, session_id: String) -> CmdResult<()> {
    if let Some(s) = state.sessions.lock().map_err(err)?.get_mut(&session_id) {
        s.cancel_transfer();
    }
    Ok(())
}

/// Send BREAK on a serial session.
#[tauri::command]
async fn session_break(state: State<'_, AppState>, session_id: String) -> CmdResult<()> {
    let mut sessions = state.sessions.lock().map_err(err)?;
    let s = sessions.get_mut(&session_id).ok_or("session closed")?;
    s.send_break().map_err(err)
}

/// Where a saved connection goes, with its inherited login settings and its
/// jump host (itself a saved SSH connection, resolved the same way).
fn network_target(tree: &Tree, id: &str, depth: usize) -> CmdResult<TerminalTarget> {
    if depth > 8 {
        return Err("jump hosts form a loop".into());
    }
    let c = tree.connection(id).map_err(err)?;
    let Endpoint::Network { host, port } = &c.endpoint else {
        return Err(format!("{} is a serial connection", c.name));
    };
    let settings = tree.resolve(&c.id).map_err(err)?.settings;
    let mut t = TerminalTarget::new(host.clone(), *port);
    t.keepalive_secs = settings.keepalive_secs;
    // A named credential (often set on a folder) supplies the user name and
    // pools the saved password, unless the connection names another user.
    let cred = settings
        .credential_id
        .as_deref()
        .and_then(|cid| tree.credentials.get(cid))
        .filter(|cr| cr.username.is_empty() || c.overrides.username.as_ref().is_none_or(|own| *own == cr.username));
    t.username = match cred {
        Some(cr) if !cr.username.is_empty() => Some(cr.username.clone()),
        _ => settings.username,
    };
    t.credential_key = cred.map(|cr| linecard_core_model::Credential::slot(&cr.id));
    if let Some(jump) = settings.jump_host.filter(|j| j != id) {
        let hop = tree
            .connection(&jump)
            .map_err(|_| format!("the jump host for {} no longer exists", c.name))?;
        if hop.kind != ConnectionKind::Ssh {
            return Err(format!("jump host {} must be an SSH connection", hop.name));
        }
        t.jump = Some(Box::new(network_target(tree, &jump, depth + 1)?));
    }
    Ok(t)
}

/// Terminal output to the window, skipped (and counted) while the window has
/// too much unread; see `flow`.
fn send_output(flow: &flow::Flow, skipped: &flow::Skipped, data: Vec<u8>) {
    let len = data.len();
    if !flow.send(data) {
        skipped.add(len);
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn open_session(
    app: AppHandle,
    state: State<'_, AppState>,
    connection_id: String,
    kind: ConnectionKind,
    endpoint: String,
    cols: u16,
    rows: u16,
    on_event: Channel<InvokeResponseBody>,
) -> CmdResult<String> {
    enum Plan {
        Network(ConnectionKind, TerminalTarget),
        Serial(SerialSettings),
    }
    // Saved connections use their stored endpoint and inherited settings;
    // quick-connect uses what the UI sent.
    let (plan, settings, name) = {
        let lib = state.lib.lock().map_err(err)?;
        let tree = lib.tree();
        match tree.connection(&connection_id) {
            Ok(c) => {
                let settings = tree.resolve(&c.id).map_err(err)?.settings;
                let plan = match &c.endpoint {
                    Endpoint::Serial(s) => Plan::Serial(s.clone()),
                    Endpoint::Network { .. } => {
                        let mut t = network_target(tree, &c.id, 0)?;
                        // Port forwards belong to the connection opened, not its jump hosts.
                        t.forwards = c.forwards.clone();
                        Plan::Network(c.kind, t)
                    }
                };
                (plan, settings, c.name.clone())
            }
            Err(_) if kind == ConnectionKind::Serial => {
                let s = parse_serial(&endpoint).ok_or("expected a port and baud rate, e.g. COM3 9600")?;
                let name = s.port.clone();
                (Plan::Serial(s), tree.global.clone(), name)
            }
            Err(_) => {
                let (user, host, port) = parse_endpoint(&endpoint, kind).ok_or("could not read host and port")?;
                let mut t = TerminalTarget::new(host.clone(), port);
                t.username = user;
                t.keepalive_secs = tree.global.keepalive_secs;
                (Plan::Network(kind, t), tree.global.clone(), host)
            }
        }
    };

    // Session log, if this connection (or its folder, or the global default) asks for one.
    let mut log = None;
    if settings.log_enabled == Some(true) {
        let path = logging::log_path(
            settings.log_path_template.as_deref(),
            &state.log_dir,
            &name,
            &endpoint,
            chrono::Local::now(),
        );
        match SessionLog::open(path.clone(), settings.log_timestamps == Some(true)) {
            Ok(mut l) => {
                l.note(&format!("{name} ({endpoint}) session opened"));
                let _ = on_event.send(InvokeResponseBody::Raw(
                    format!("\x1b[2mLogging to {}\x1b[0m\r\n", path.display()).into_bytes(),
                ));
                log = Some(l);
            }
            Err(e) => {
                let _ = on_event.send(InvokeResponseBody::Raw(
                    format!("\x1b[33mCould not start the session log: {e}\x1b[0m\r\n").into_bytes(),
                ));
            }
        }
    }

    let ssh = state.ssh.clone();
    let who = format!("{kind:?} {endpoint}");
    let logon_steps = settings.logon_actions.clone().unwrap_or_default();
    let logon_channel = on_event.clone();
    // Scripts read the session's output from this.
    let tap = Arc::new(linecard_script::Tap::default());
    let sink_tap = tap.clone();
    let (flow, skipped) = flow::terminal(on_event.clone());
    let sink: linecard_proto::EventSink = Box::new(move |e| {
        match &e {
            linecard_proto::SessionEvent::Data(d) => sink_tap.push(d),
            linecard_proto::SessionEvent::Connected => sink_tap.set_connected(),
            linecard_proto::SessionEvent::Disconnected { reason } => sink_tap.end(reason.clone()),
            _ => {}
        }
        if let linecard_proto::SessionEvent::Disconnected { reason: Some(r) } = &e {
            debuglog::write("session", &format!("{who}: {r}"));
        }
        if let Some(l) = &mut log {
            match &e {
                linecard_proto::SessionEvent::Data(d) => l.write(d),
                linecard_proto::SessionEvent::Disconnected { reason } => l.note(&format!(
                    "session closed{}",
                    reason.as_ref().map(|r| format!(": {r}")).unwrap_or_default()
                )),
                _ => {}
            }
        }
        // Output goes as raw bytes: as JSON every byte became a number (about
        // four times the size, and slow to parse) on the busiest path there is.
        match e {
            linecard_proto::SessionEvent::Data(d) => send_output(&flow, &skipped, d),
            e => gfx::send_json(&on_event, &SessionEventDto::from(e)),
        }
    });
    // Telnet and serial connect before returning; SSH returns at once and
    // reports progress as events.
    // A remote `sz` or `rz` is noticed here. Telnet isn't 8-bit clean unless
    // the server agrees to binary mode, so there every control byte is escaped.
    let (gate, sink) = linecard_proto::zgate::Gate::new(sink, kind == ConnectionKind::Telnet);
    let session = tauri::async_runtime::spawn_blocking(move || match plan {
        Plan::Serial(s) => linecard_proto::connect_serial(&s, sink),
        Plan::Network(kind, mut target) => {
            target.cols = cols;
            target.rows = rows;
            linecard_proto::connect_terminal(kind, &target, &ssh, sink)
        }
    })
    .await
    .map_err(err)?
    .map_err(err)?;
    let session = gate.wrap(session);

    let id = new_id();
    state.sessions.lock().map_err(err)?.insert(id.clone(), session);
    logon::spawn(
        tap.clone(),
        logon_steps,
        logon::AppIo {
            app,
            session: id.clone(),
            channel: logon_channel,
        },
    );
    state.scripting.register(
        &id,
        scripting::Entry {
            name,
            kind: scripting::kind_name(kind),
            endpoint,
            connection: (!connection_id.starts_with("quick-")).then_some(connection_id),
            tap,
        },
    );
    Ok(id)
}

/// The shells this computer can open in a tab.
#[tauri::command]
async fn local_shells() -> CmdResult<Vec<dto::LocalShellDto>> {
    // Listing WSL distributions runs wsl.exe, which can take a moment.
    let shells = tauri::async_runtime::spawn_blocking(linecard_proto::local::local_shells)
        .await
        .map_err(err)?;
    Ok(shells
        .into_iter()
        .map(|s| dto::LocalShellDto { id: s.id, name: s.name })
        .collect())
}

/// Open a local shell (one from `local_shells`, by id) in a terminal tab.
#[tauri::command]
async fn open_local_session(
    state: State<'_, AppState>,
    shell_id: String,
    cols: u16,
    rows: u16,
    on_event: Channel<InvokeResponseBody>,
) -> CmdResult<String> {
    let tap = Arc::new(linecard_script::Tap::default());
    let sink_tap = tap.clone();
    let (flow, skipped) = flow::terminal(on_event.clone());
    let sink: linecard_proto::EventSink = Box::new(move |e| {
        match &e {
            linecard_proto::SessionEvent::Data(d) => sink_tap.push(d),
            linecard_proto::SessionEvent::Connected => sink_tap.set_connected(),
            linecard_proto::SessionEvent::Disconnected { reason } => sink_tap.end(reason.clone()),
            _ => {}
        }
        match e {
            linecard_proto::SessionEvent::Data(d) => send_output(&flow, &skipped, d),
            e => gfx::send_json(&on_event, &SessionEventDto::from(e)),
        }
    });
    let shell = shell_id.clone();
    let session = tauri::async_runtime::spawn_blocking(move || {
        linecard_proto::local::LocalSession::spawn(&shell, cols, rows, sink)
    })
    .await
    .map_err(err)?
    .map_err(err)?;
    let id = new_id();
    state
        .sessions
        .lock()
        .map_err(err)?
        .insert(id.clone(), Box::new(session));
    state.scripting.register(
        &id,
        scripting::Entry {
            name: shell_id.clone(),
            kind: "local".into(),
            endpoint: shell_id,
            connection: None,
            tap,
        },
    );
    Ok(id)
}

/// Input as raw bytes, with the session id in the `x-session` header.
#[tauri::command]
fn session_write(state: State<AppState>, request: Request<'_>) -> CmdResult<()> {
    let data = body_bytes(request.body())?;
    let session_id = request
        .headers()
        .get("x-session")
        .and_then(|v| v.to_str().ok())
        .ok_or("missing x-session")?;
    let mut sessions = state.sessions.lock().map_err(err)?;
    let s = sessions.get_mut(session_id).ok_or("session closed")?;
    // Never blocks: sessions queue their writes (a held lock here would stall
    // every tab, and this runs on the window's thread).
    s.write(&data).map_err(err)
}

/// The bytes of a command sent as raw bytes. If one IPC request ever fails,
/// Tauri's script switches the window to its fallback channel for good, and
/// that sends bytes as a JSON list of numbers instead; take those too, or
/// typing stops working in every tab until Linecard restarts.
pub(crate) fn body_bytes(body: &InvokeBody) -> CmdResult<std::borrow::Cow<'_, [u8]>> {
    match body {
        InvokeBody::Raw(data) => Ok(std::borrow::Cow::Borrowed(data)),
        InvokeBody::Json(serde_json::Value::Array(items)) => items
            .iter()
            .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect::<Option<Vec<u8>>>()
            .map(std::borrow::Cow::Owned)
            .ok_or_else(|| "expected bytes".into()),
        _ => Err("expected bytes".into()),
    }
}

#[tauri::command]
fn session_resize(state: State<AppState>, session_id: String, cols: u16, rows: u16) -> CmdResult<()> {
    let mut sessions = state.sessions.lock().map_err(err)?;
    let s = sessions.get_mut(&session_id).ok_or("session closed")?;
    s.resize(cols, rows).map_err(err)
}

/// Answer a host-key or credential prompt.
#[tauri::command]
fn session_reply(state: State<AppState>, session_id: String, reply: PromptReplyDto) -> CmdResult<()> {
    let mut sessions = state.sessions.lock().map_err(err)?;
    let s = sessions.get_mut(&session_id).ok_or("session closed")?;
    s.reply(reply.into()).map_err(err)
}

#[tauri::command]
fn session_close(state: State<AppState>, session_id: String) -> CmdResult<()> {
    if let Some(mut s) = state.sessions.lock().map_err(err)?.remove(&session_id) {
        let _ = s.close();
    }
    state.scripting.unregister(&session_id);
    Ok(())
}

/// Startup progress: `None` while the library and sync engine are opening.
struct Boot(tokio::sync::watch::Sender<Option<Result<(), String>>>);

impl Default for Boot {
    fn default() -> Self {
        Boot(tokio::sync::watch::channel(None).0)
    }
}

/// Waits until startup has finished, so the page can show a splash first.
#[tauri::command]
async fn app_ready(boot: State<'_, Boot>) -> Result<(), String> {
    let mut rx = boot.0.subscribe();
    let done = rx.wait_for(|r| r.is_some()).await.map_err(|e| e.to_string())?;
    done.clone().unwrap_or(Ok(()))
}

/// The work that used to run in `setup`, now on its own thread.
fn boot(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    // LINECARD_DATA_DIR runs a separate profile (e.g. a second
    // "computer" for trying sync on one machine).
    let data = match std::env::var_os("LINECARD_DATA_DIR") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => app.path().app_data_dir()?,
    };
    debuglog::init(&data, &app.package_info().version.to_string());
    crash::init(&data);
    let mut lib = Library::open(&data.join("library.db"), seed_starter)
        .map_err(|e| format!("could not open the connection library: {e}"))?;
    highlight::migrate(&mut lib, PREFERENCES_KEY)?;
    // Secrets live in the OS keychain; this file only lists what's saved.
    let vault = Arc::new(Vault::keychain(data.join("credentials.json")));
    app.manage(AppState {
        lib: Mutex::new(lib),
        sessions: Mutex::new(HashMap::new()),
        gfx: Mutex::new(HashMap::new()),
        sftp: Mutex::new(HashMap::new()),
        ssh: ssh_options(app, vault.clone()),
        vault,
        log_dir: default_log_dir(app),
        data_dir: data.clone(),
        sync: sync::SyncEngine::default(),
        scripting: scripting::Scripting::default(),
    });
    sync::SyncEngine::start(app);
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();
    // One window: a second launch (command line or link) opens its tab there.
    // A separate profile (LINECARD_DATA_DIR) runs as its own instance.
    if std::env::var_os("LINECARD_DATA_DIR").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            launch::second_instance(app, argv, &cwd)
        }));
    }
    builder
        .manage(launch::Pending(std::sync::Mutex::new(
            std::env::args().skip(1).collect(),
        )))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Boot::default())
        .setup(|app| {
            // Opening the library, the keychain and the sync engine can take
            // a while; doing it here would keep the window from handling
            // messages ("Not Responding") until it finished. The page shows a
            // splash and waits for `app_ready` instead.
            let handle = app.handle().clone();
            std::thread::Builder::new()
                .name("startup".into())
                .spawn(move || {
                    let result = boot(&handle).map_err(|e| e.to_string());
                    if let Err(e) = &result {
                        debuglog::write("startup", e);
                    }
                    handle.state::<Boot>().0.send_replace(Some(result));
                })?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_ready,
            scripting::script_status,
            scripting::script_list,
            scripting::script_new,
            scripting::script_run,
            scripting::script_stop,
            scripting::script_answer,
            scripting::session_focus,
            scripting::script_screen_reply,
            sftp::sftp_cancel,
            sftp::sftp_chmod,
            scripting::open_scripts_folder,
            get_tree,
            move_node,
            set_sort,
            get_root_sort,
            create_folder,
            get_connection,
            inherited_settings,
            save_connection,
            rename_node,
            delete_node,
            duplicate_connection,
            ack_change,
            ack_all,
            revert_op,
            get_preferences,
            set_preferences,
            list_saved_passwords,
            get_logging,
            import_sources,
            import_preview,
            import_apply,
            set_logging,
            forget_saved_password,
            debug_log_text,
            open_debug_log_folder,
            log_debug,
            password_target,
            set_connection_password,
            get_devices,
            get_sync_state,
            get_folder_settings,
            save_folder_settings,
            secrets::get_password_sync,
            secrets::enable_password_sync,
            secrets::disable_password_sync,
            gfx::open_gfx_session,
            gfx::gfx_pointer,
            gfx::gfx_wheel,
            gfx::gfx_key,
            gfx::gfx_text,
            gfx::gfx_clipboard,
            gfx::gfx_reply,
            gfx::gfx_resize,
            gfx::gfx_close,
            flow::output_ack,
            launch::take_launch,
            launch::link_handler_status,
            launch::set_link_handler,
            launch::cli_path_status,
            launch::set_cli_path,
            highlight::get_highlight,
            highlight::effective_highlight,
            get_scrollback,
            set_scrollback,
            effective_scrollback,
            snippets::list_snippets,
            snippets::snippets_for,
            snippets::save_snippet,
            snippets::delete_snippet,
            snippets::reorder_snippets,
            sftp::sftp_open,
            sftp::sftp_reply,
            sftp::sftp_list,
            sftp::sftp_resolve,
            sftp::sftp_mkdir,
            sftp::sftp_rename,
            sftp::sftp_remove,
            sftp::sftp_download,
            sftp::sftp_upload,
            sftp::sftp_close,
            shares::rdp_share_supported,
            shares::get_rdp_share,
            shares::set_rdp_share,
            stage::stage_begin,
            stage::stage_mkdir,
            stage::stage_write,
            stage::stage_end,
            highlight::save_highlight_profile,
            highlight::delete_highlight_profile,
            credentials::list_credentials,
            credentials::save_credential,
            credentials::delete_credential,
            highlight::set_default_highlight,
            highlight::securecrt_keyword_files,
            highlight::import_highlight,
            get_sync_config,
            sync_setup,
            sync_phrase,
            sync_now,
            sync_rotate,
            sync_disable,
            open_session,
            local_shells,
            open_local_session,
            session_write,
            session_resize,
            session_reply,
            session_break,
            session_transfer,
            session_cancel_transfer,
            session_zmodem,
            list_serial_ports,
            session_close,
        ])
        .build(tauri::generate_context!())
        .expect("error while starting Linecard")
        .run(|_app, _event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = _event {
                launch::opened_urls(_app, urls.into_iter().map(|u| u.to_string()).collect());
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Folders "f1", "f2" and connections named by id in "dc", plus "x" at
    /// the top level; every `order` reversed against the names.
    fn sortable() -> Tree {
        let mut t = Tree::default();
        let folder = |id: &str, parent: Option<&str>, order: f64| Folder {
            id: id.into(),
            name: id.into(),
            parent: parent.map(Into::into),
            order,
            color: None,
            defaults: Settings::default(),
            sort: SortMode::Name,
        };
        let conn = |id: &str, folder: Option<&str>, order: f64| Connection {
            id: id.into(),
            name: id.into(),
            folder: folder.map(Into::into),
            order,
            kind: ConnectionKind::Ssh,
            endpoint: Endpoint::network(ConnectionKind::Ssh, id),
            overrides: Settings::default(),
            notes: String::new(),
            tags: vec![],
            forwards: vec![],
        };
        t.add_folder(folder("dc", None, 0.0)).unwrap();
        t.add_folder(folder("f1", Some("dc"), 1.0)).unwrap();
        t.add_folder(folder("f2", Some("dc"), 0.0)).unwrap();
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            t.add_connection(conn(id, Some("dc"), 2.0 - i as f64)).unwrap();
        }
        t.add_connection(conn("x", None, 0.0)).unwrap();
        t
    }

    fn shown(t: &Tree, parent: Option<&str>) -> Vec<String> {
        let folders = t.child_folders(parent).into_iter().map(|f| f.id.clone());
        folders
            .chain(t.child_connections(parent).into_iter().map(|c| c.id.clone()))
            .collect()
    }

    #[test]
    fn reorders_within_a_custom_folder() {
        let mut t = sortable();
        assert_eq!(shown(&t, Some("dc")), ["f1", "f2", "a", "b", "c"]);
        t.set_sort_mode(Some("dc"), SortMode::Custom).unwrap();
        assert_eq!(shown(&t, Some("dc")), ["f2", "f1", "c", "b", "a"]);
        // Drag "c" (row 2) to just below "a" (index counts the dragged row).
        move_in_tree(&mut t, "c", Some("dc"), 5).unwrap();
        assert_eq!(shown(&t, Some("dc")), ["f2", "f1", "b", "a", "c"]);
        // And "a" to the top of the connections.
        move_in_tree(&mut t, "a", Some("dc"), 2).unwrap();
        assert_eq!(shown(&t, Some("dc")), ["f2", "f1", "a", "b", "c"]);
        move_in_tree(&mut t, "f1", Some("dc"), 0).unwrap();
        assert_eq!(shown(&t, Some("dc")), ["f1", "f2", "a", "b", "c"]);
        // Something dragged in from elsewhere lands where it was dropped.
        move_in_tree(&mut t, "x", Some("dc"), 3).unwrap();
        assert_eq!(shown(&t, Some("dc")), ["f1", "f2", "a", "x", "b", "c"]);
    }

    #[test]
    fn a_name_sorted_folder_keeps_its_custom_order_for_later() {
        let mut t = sortable();
        // Dropped "first" into a name-sorted folder, it still shows by name...
        move_in_tree(&mut t, "x", Some("dc"), 2).unwrap();
        assert_eq!(shown(&t, Some("dc")), ["f1", "f2", "a", "b", "c", "x"]);
        // ...and joins the end of the custom order, which was left alone.
        t.set_sort_mode(Some("dc"), SortMode::Custom).unwrap();
        assert_eq!(shown(&t, Some("dc")), ["f2", "f1", "c", "b", "a", "x"]);
        // Dragging within a name-sorted folder changes nothing.
        t.set_sort_mode(Some("dc"), SortMode::Name).unwrap();
        let before = t.clone();
        move_in_tree(&mut t, "a", Some("dc"), 5).unwrap();
        assert_eq!(t.connection("a"), before.connection("a"));
        assert_eq!(t.connection("c"), before.connection("c"));
    }

    #[test]
    fn the_top_level_has_its_own_sort_mode() {
        let mut t = sortable();
        t.add_folder(Folder {
            id: "aa".into(),
            name: "aa".into(),
            parent: None,
            order: 5.0,
            color: None,
            defaults: Settings::default(),
            sort: SortMode::Name,
        })
        .unwrap();
        assert_eq!(shown(&t, None), ["aa", "dc", "x"]);
        t.set_sort_mode(None, SortMode::Custom).unwrap();
        assert_eq!(shown(&t, None), ["dc", "aa", "x"]);
        move_in_tree(&mut t, "aa", None, 0).unwrap();
        assert_eq!(shown(&t, None), ["aa", "dc", "x"]);
        assert_eq!(t.sort_mode(Some("dc")), SortMode::Name, "folders keep their own mode");
    }

    #[test]
    fn bytes_come_raw_or_as_the_fallback_channel_sends_them() {
        let raw = InvokeBody::Raw(b"ls\r".to_vec());
        assert_eq!(&*body_bytes(&raw).unwrap(), b"ls\r");
        // What Tauri's postMessage fallback makes of a Uint8Array.
        let listed = InvokeBody::Json(serde_json::json!([108, 115, 13]));
        assert_eq!(&*body_bytes(&listed).unwrap(), b"ls\r");
        for bad in [
            serde_json::json!([256]),
            serde_json::json!(["a"]),
            serde_json::json!({"0": 1}),
        ] {
            assert!(body_bytes(&InvokeBody::Json(bad)).is_err());
        }
    }

    #[test]
    fn op_ids_round_trip() {
        let h = Hlc {
            wall_ms: 1_730_000_000_000,
            counter: 3,
            device: "0192f3a1-7c2e-7b10-9d4e-1a2b3c4d5e6f".into(),
        };
        assert_eq!(decode_op_id(&encode_op_id(&h)), Some(h));
        assert_eq!(decode_op_id("garbage"), None);
    }

    #[test]
    fn endpoint_parsing() {
        let p = |s| parse_endpoint(s, ConnectionKind::Ssh);
        assert_eq!(p("sw1:2222"), Some((None, "sw1".into(), 2222)));
        assert_eq!(p("admin@10.0.0.1"), Some((Some("admin".into()), "10.0.0.1".into(), 22)));
        assert_eq!(p("admin@sw1:2222"), Some((Some("admin".into()), "sw1".into(), 2222)));
        assert_eq!(p("[fe80::1]:2222"), Some((None, "fe80::1".into(), 2222)));
        assert_eq!(
            p("fe80::1"),
            Some((None, "fe80::1".into(), 22)),
            "bare IPv6, default port"
        );
        assert_eq!(p("sw1:notaport"), None);
        assert_eq!(p(""), None);
        assert_eq!(
            parse_endpoint("cs1", ConnectionKind::Telnet),
            Some((None, "cs1".into(), 23))
        );
    }

    fn draft(kind: ConnectionKind) -> ConnectionDraftDto {
        ConnectionDraftDto {
            id: None,
            folder_id: None,
            name: " core1 ".into(),
            kind,
            host: " 10.0.0.1 ".into(),
            port: 22,
            serial: None,
            username: Some("  ".into()),
            tab_color: Some("#d64545".into()),
            jump_host: None,
            log: None,
            highlight: None,
            credential: None,
            logon_actions: None,
            scrollback: Some(250_000),
            forwards: vec![],
            notes: String::new(),
        }
    }

    #[test]
    fn the_ui_tree_carries_the_colors_to_draw() {
        let mut tree = Tree::default();
        seed_starter(&mut tree);
        let mut conn = tree
            .connections()
            .find(|c| c.folder.is_some())
            .expect("a starter connection in a folder")
            .clone();
        let folder = conn.folder.clone().unwrap();
        tree.folder_mut(&folder).unwrap().defaults.tab_color = Some("#d64545".into());

        // id -> tabColor of every node.
        let colors = |tree: &Tree| {
            let json = serde_json::to_value(dto::tree_dto(tree, &Default::default(), None)).unwrap();
            let mut stack = json.as_array().unwrap().clone();
            let mut out = std::collections::BTreeMap::new();
            while let Some(n) = stack.pop() {
                stack.extend(n["children"].as_array().cloned().unwrap_or_default());
                let color = n["tabColor"].as_str().map(str::to_string);
                out.insert(n["id"].as_str().unwrap().to_string(), color);
            }
            out
        };
        let before = colors(&tree);
        assert_eq!(
            before[&folder].as_deref(),
            Some("#d64545"),
            "the folder shows its color"
        );
        assert_eq!(before[&conn.id].as_deref(), Some("#d64545"));

        // "none" on the connection is saved as is, and nothing is drawn.
        let mut d = draft(ConnectionKind::Ssh);
        d.tab_color = Some("none".into());
        d.apply_to(&mut conn).unwrap();
        assert_eq!(ConnectionDraftDto::from(&conn).tab_color.as_deref(), Some("none"));
        *tree.connection_mut(&conn.id).unwrap() = conn.clone();
        let after = colors(&tree);
        assert_eq!(after[&conn.id], None);
        assert_eq!(after[&folder].as_deref(), Some("#d64545"));
    }

    #[test]
    fn drafts_validate_and_round_trip() {
        let mut tree = Tree::default();
        seed_starter(&mut tree);
        let mut conn = tree.connections().next().unwrap().clone();

        draft(ConnectionKind::Ssh).apply_to(&mut conn).unwrap();
        assert_eq!(conn.name, "core1");
        assert_eq!(conn.endpoint.label(), "10.0.0.1:22");
        assert_eq!(conn.overrides.username, None, "blank username inherits");
        let back = ConnectionDraftDto::from(&conn);
        assert_eq!(back.tab_color.as_deref(), Some("#d64545"));
        assert_eq!(back.scrollback, Some(100_000), "scrollback is capped");

        let mut bad = draft(ConnectionKind::Ssh);
        bad.host = " ".into();
        assert!(bad.apply_to(&mut conn).is_err());
        let mut bad = draft(ConnectionKind::Telnet);
        bad.port = 0;
        assert!(bad.apply_to(&mut conn).is_err());
        assert!(
            draft(ConnectionKind::Serial).apply_to(&mut conn).is_err(),
            "serial needs settings"
        );
    }

    #[test]
    fn scrollback_comes_from_the_connection_its_folder_or_settings() {
        let mut tree = Tree::default();
        seed_starter(&mut tree);
        let conn = tree.connections().next().unwrap().clone();
        let id = Some(conn.id.as_str());
        assert_eq!(scrollback_for(&tree, id), 2500, "default");
        tree.global.scrollback_lines = Some(1000);
        assert_eq!(scrollback_for(&tree, id), 1000, "Settings");
        assert_eq!(scrollback_for(&tree, None), 1000, "local shells and quick connects");
        assert_eq!(scrollback_for(&tree, Some("quick-x")), 1000, "unsaved connections");
        if let Some(folder) = conn.folder.as_deref() {
            tree.folder_mut(folder).unwrap().defaults.scrollback_lines = Some(5000);
            assert_eq!(scrollback_for(&tree, id), 5000, "folder");
        }
        tree.connection_mut(&conn.id).unwrap().overrides.scrollback_lines = Some(300);
        assert_eq!(scrollback_for(&tree, id), 300, "connection");
    }

    #[test]
    fn jump_hosts_resolve_through_folders_and_reject_loops() {
        let ssh = |id: &str, folder: Option<&str>, jump: Option<&str>| Connection {
            id: id.into(),
            name: id.into(),
            folder: folder.map(Into::into),
            order: 0.0,
            kind: ConnectionKind::Ssh,
            endpoint: Endpoint::network(ConnectionKind::Ssh, format!("{id}.lab")),
            overrides: Settings {
                jump_host: jump.map(Into::into),
                ..Default::default()
            },
            notes: String::new(),
            tags: vec![],
            forwards: vec![],
        };
        let mut tree = Tree::default();
        tree.add_folder(Folder {
            id: "dc".into(),
            name: "DC".into(),
            parent: None,
            order: 0.0,
            color: None,
            defaults: Settings {
                jump_host: Some("bastion".into()),
                ..Default::default()
            },
            sort: Default::default(),
        })
        .unwrap();
        tree.add_connection(ssh("bastion", Some("dc"), None)).unwrap();
        tree.add_connection(ssh("core1", Some("dc"), None)).unwrap();

        let t = network_target(&tree, "core1", 0).unwrap();
        assert_eq!(t.host, "core1.lab");
        let hop = t.jump.expect("inherits the folder's jump host");
        assert_eq!(hop.host, "bastion.lab");
        assert!(hop.jump.is_none(), "the bastion doesn't jump through itself");

        tree.add_connection(ssh("a", None, Some("b"))).unwrap();
        tree.add_connection(ssh("b", None, Some("a"))).unwrap();
        assert_eq!(network_target(&tree, "a", 0).unwrap_err(), "jump hosts form a loop");
    }

    #[test]
    fn password_slots_match_the_ones_logins_use() {
        let conn = |id: &str, kind: ConnectionKind, user: Option<&str>, cred: Option<&str>| Connection {
            id: id.into(),
            name: id.into(),
            folder: None,
            order: 0.0,
            kind,
            endpoint: Endpoint::network(kind, format!("{id}.lab")),
            overrides: Settings {
                username: user.map(Into::into),
                credential_id: cred.map(Into::into),
                ..Default::default()
            },
            notes: String::new(),
            tags: vec![],
            forwards: vec![],
        };
        let mut tree = Tree::default();
        tree.add_connection(conn("sw", ConnectionKind::Ssh, Some("admin"), None))
            .unwrap();
        tree.add_connection(conn("bare", ConnectionKind::Ssh, None, None))
            .unwrap();
        tree.add_connection(conn("pc", ConnectionKind::Rdp, None, None))
            .unwrap();
        tree.add_connection(conn("screen", ConnectionKind::Vnc, None, None))
            .unwrap();
        tree.credentials.insert(
            "c1".into(),
            linecard_core_model::Credential {
                id: "c1".into(),
                name: "NetOps".into(),
                username: "netops".into(),
            },
        );
        tree.add_connection(conn("shared", ConnectionKind::Ssh, None, Some("c1")))
            .unwrap();
        tree.add_connection(conn("same", ConnectionKind::Ssh, Some("netops"), Some("c1")))
            .unwrap();
        tree.add_connection(conn("other", ConnectionKind::Ssh, Some("root"), Some("c1")))
            .unwrap();
        tree.add_connection(conn("gone", ConnectionKind::Ssh, Some("admin"), Some("deleted")))
            .unwrap();

        let slot = |id: &str, user: Option<&str>| password_slot(&tree, id, user);
        assert_eq!(
            slot("sw", None).unwrap(),
            ("ssh:admin@sw.lab:22".into(), "admin@sw.lab".into())
        );
        // A typed name wins over the connection's own.
        assert_eq!(slot("sw", Some(" root ")).unwrap().0, "ssh:root@sw.lab:22");
        assert!(slot("bare", None).is_err(), "no user name to key the password by");
        assert_eq!(slot("pc", Some("DOM\\bob")).unwrap().0, "rdp:DOM\\bob@pc.lab:3389");
        assert_eq!(
            slot("screen", None).unwrap(),
            ("vnc:screen.lab:5900".into(), "VNC screen.lab".into())
        );
        // A credential supplies the user name and pools the password...
        assert_eq!(slot("shared", None).unwrap().0, "cred:c1");
        assert_eq!(
            network_target(&tree, "shared", 0).unwrap().username.as_deref(),
            Some("netops")
        );
        assert_eq!(slot("same", None).unwrap().0, "cred:c1");
        // ...unless the connection logs in as someone else.
        assert_eq!(slot("other", None).unwrap().0, "ssh:root@other.lab:22");
        // A deleted credential is ignored.
        assert_eq!(slot("gone", None).unwrap().0, "ssh:admin@gone.lab:22");
    }

    #[test]
    fn serial_quick_connect() {
        let s = parse_serial("COM3 115200").unwrap();
        assert_eq!((s.port.as_str(), s.baud, s.data_bits), ("COM3", 115200, 8));
        assert_eq!(parse_serial("COM4").unwrap().baud, 9600);
        assert_eq!(parse_serial("COM3 fast"), None);
        assert_eq!(parse_serial(""), None);
    }

    #[test]
    fn next_order_appends() {
        assert_eq!(next_order([].into_iter()), 0.0);
        assert_eq!(next_order([0.0, 3.0, 1.5].into_iter()), 4.0);
    }
}

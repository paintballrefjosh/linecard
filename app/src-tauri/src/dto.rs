//! JSON shapes sent to the UI. Keep in sync with app/src/types.ts.

use linecard_core_model::{
    Connection, ConnectionKind, Endpoint, FlowControl, LogonStep, Parity, PortForward, SerialSettings, Settings,
    SortMode, Tree,
};
use linecard_core_sync::{ChangeKind, ChangeTracker, PendingChange, Value};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldDiffDto {
    pub field: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeEntryDto {
    pub op_id: String,
    pub kind: ChangeKind,
    pub device: String,
    pub at: u64,
    pub fields: Vec<FieldDiffDto>,
}

#[derive(Serialize)]
pub struct PendingChangeDto {
    pub kind: ChangeKind,
    pub entries: Vec<ChangeEntryDto>,
}

impl From<&PendingChange> for PendingChangeDto {
    fn from(p: &PendingChange) -> Self {
        let show = |v: &Option<Value>| v.as_ref().map(|v| v.to_string());
        PendingChangeDto {
            kind: p.kind,
            entries: p
                .entries
                .iter()
                .map(|e| ChangeEntryDto {
                    op_id: crate::encode_op_id(&e.op),
                    kind: e.kind,
                    device: e.op.device.clone(),
                    at: e.op.wall_ms,
                    fields: e
                        .fields
                        .iter()
                        .filter(|f| f.field != linecard_core_sync::DELETED_FIELD)
                        .map(|f| FieldDiffDto {
                            field: f.field.clone(),
                            before: show(&f.before),
                            after: show(&f.after),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TreeNodeDto {
    Folder {
        id: String,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        /// The color to draw, own or inherited.
        #[serde(rename = "tabColor", skip_serializing_if = "Option::is_none")]
        tab_color: Option<String>,
        /// How the folder orders its children.
        sort: SortMode,
        #[serde(skip_serializing_if = "Option::is_none")]
        change: Option<PendingChangeDto>,
        children: Vec<TreeNodeDto>,
    },
    Connection {
        id: String,
        name: String,
        kind: ConnectionKind,
        endpoint: String,
        #[serde(rename = "tabColor", skip_serializing_if = "Option::is_none")]
        tab_color: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        change: Option<PendingChangeDto>,
    },
}

/// Build the UI tree for `parent` (None = top level), folders first.
pub fn tree_dto(tree: &Tree, changes: &ChangeTracker, parent: Option<&str>) -> Vec<TreeNodeDto> {
    let change = |id: &str| changes.get(id).map(PendingChangeDto::from);
    let folders = tree.child_folders(parent).into_iter().map(|f| TreeNodeDto::Folder {
        id: f.id.clone(),
        name: f.name.clone(),
        color: f.color.clone(),
        tab_color: tree
            .resolve_folder(&f.id)
            .ok()
            .and_then(|r| r.settings.shown_tab_color().map(str::to_string)),
        sort: f.sort,
        change: change(&f.id),
        children: tree_dto(tree, changes, Some(&f.id)),
    });
    let conns = tree
        .child_connections(parent)
        .into_iter()
        .map(|c| TreeNodeDto::Connection {
            id: c.id.clone(),
            name: c.name.clone(),
            kind: c.kind,
            endpoint: c.endpoint.label(),
            tab_color: tree
                .resolve(&c.id)
                .ok()
                .and_then(|r| r.settings.shown_tab_color().map(str::to_string)),
            change: change(&c.id),
        });
    folders.chain(conns).collect()
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerialDto {
    pub port: String,
    pub baud: u32,
    pub data_bits: u8,
    pub parity: Parity,
    pub stop_bits: u8,
    pub flow: FlowControl,
}

/// The connection editor's form. `id: None` creates a new connection.
/// Empty `username` / `tabColor` mean "inherit"; a `tabColor` of "none" means
/// no color, whatever the folder says.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionDraftDto {
    pub id: Option<String>,
    pub folder_id: Option<String>,
    pub name: String,
    pub kind: ConnectionKind,
    pub host: String,
    pub port: u16,
    pub serial: Option<SerialDto>,
    pub username: Option<String>,
    pub tab_color: Option<String>,
    /// Id of an SSH connection to tunnel through; empty = inherit.
    #[serde(default)]
    pub jump_host: Option<String>,
    /// Session logging for this connection; null = inherit.
    #[serde(default)]
    pub log: Option<bool>,
    /// Keyword-highlight profile id; null = inherit.
    #[serde(default)]
    pub highlight: Option<String>,
    /// Named credential id; null = inherit.
    #[serde(default)]
    pub credential: Option<String>,
    /// Logon actions; null = inherit, [] = none here.
    #[serde(default)]
    pub logon_actions: Option<Vec<LogonStep>>,
    /// Lines of scrollback; null = inherit.
    #[serde(default)]
    pub scrollback: Option<u32>,
    /// SSH port forwards.
    #[serde(default)]
    pub forwards: Vec<PortForward>,
    pub notes: String,
}

impl From<&Connection> for ConnectionDraftDto {
    fn from(c: &Connection) -> Self {
        let (host, port, serial) = match &c.endpoint {
            Endpoint::Network { host, port } => (host.clone(), *port, None),
            Endpoint::Serial(s) => (
                String::new(),
                0,
                Some(SerialDto {
                    port: s.port.clone(),
                    baud: s.baud,
                    data_bits: s.data_bits,
                    parity: s.parity,
                    stop_bits: s.stop_bits,
                    flow: s.flow,
                }),
            ),
        };
        ConnectionDraftDto {
            id: Some(c.id.clone()),
            folder_id: c.folder.clone(),
            name: c.name.clone(),
            kind: c.kind,
            host,
            port,
            serial,
            username: c.overrides.username.clone(),
            tab_color: c.overrides.tab_color.clone(),
            jump_host: c.overrides.jump_host.clone(),
            log: c.overrides.log_enabled,
            highlight: c.overrides.highlight_rules.clone(),
            credential: c.overrides.credential_id.clone(),
            logon_actions: c.overrides.logon_actions.clone(),
            scrollback: c.overrides.scrollback_lines,
            forwards: c.forwards.clone(),
            notes: c.notes.clone(),
        }
    }
}

/// Logon steps as saved: blank rows dropped (a step must send something).
fn clean_steps(steps: &[LogonStep]) -> Vec<LogonStep> {
    steps
        .iter()
        .filter(|s| !s.send.trim().is_empty() || s.password_of.is_some())
        .map(|s| LogonStep {
            expect: s.expect.clone(),
            send: if s.password_of.is_some() {
                String::new()
            } else {
                s.send.clone()
            },
            password_of: s.password_of.clone().filter(|p| !p.is_empty()),
        })
        .collect()
}

fn non_empty(s: &Option<String>) -> Option<String> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

impl ConnectionDraftDto {
    /// Validate the form and write it onto `conn` (everything except id,
    /// folder and order, which the caller owns).
    pub fn apply_to(&self, conn: &mut Connection) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Name is required".into());
        }
        conn.endpoint = if self.kind == ConnectionKind::Serial {
            let s = self.serial.as_ref().ok_or("Serial settings are required")?;
            if s.port.trim().is_empty() {
                return Err("Serial port is required".into());
            }
            Endpoint::Serial(SerialSettings {
                port: s.port.trim().into(),
                baud: s.baud,
                data_bits: s.data_bits,
                parity: s.parity,
                stop_bits: s.stop_bits,
                flow: s.flow,
            })
        } else {
            let host = self.host.trim();
            if host.is_empty() {
                return Err("Host is required".into());
            }
            if self.port == 0 {
                return Err("Port must be 1–65535".into());
            }
            Endpoint::Network {
                host: host.into(),
                port: self.port,
            }
        };
        conn.name = name.into();
        conn.kind = self.kind;
        conn.overrides.username = non_empty(&self.username);
        conn.overrides.tab_color = non_empty(&self.tab_color);
        conn.overrides.log_enabled = self.log;
        conn.overrides.highlight_rules = non_empty(&self.highlight);
        conn.overrides.credential_id = non_empty(&self.credential);
        conn.overrides.logon_actions = self.logon_actions.as_deref().map(clean_steps);
        conn.overrides.scrollback_lines = self.scrollback.map(clamp_scrollback);
        conn.forwards = if self.kind == ConnectionKind::Ssh {
            self.forwards.clone()
        } else {
            vec![]
        };
        if let Some((f, p)) = conn.forwards.iter().find_map(|f| f.problem().map(|p| (f, p))) {
            return Err(format!("Port forward {}: {p}", f.label()));
        }
        conn.overrides.jump_host = non_empty(&self.jump_host).filter(|j| Some(j) != self.id.as_ref());
        conn.notes = self.notes.clone();
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceDto {
    pub id: String,
    pub name: String,
    pub os: String,
    pub app_version: String,
    pub protocol_version: u32,
    pub last_seen: u64,
    pub transport: String,
    pub pending_ops: u32,
    pub is_this_device: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum SyncStateDto {
    Off,
    Synced { transport: String, at: u64 },
    Syncing { transport: String },
    Offline { pending: u32 },
    Error { message: String },
}

#[derive(Clone, Serialize)]
pub struct ForwardStateDto {
    pub label: String,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostsLineDto {
    pub path: String,
    pub line: usize,
}

#[derive(Clone, Serialize)]
pub struct PromptFieldDto {
    pub label: String,
    pub echo: bool,
}

#[derive(Clone, Serialize)]
#[serde(tag = "event", rename_all = "camelCase")]
pub enum SessionEventDto {
    Connected,
    Data {
        data: Vec<u8>,
    },
    Title {
        title: String,
    },
    /// SSH port forwards and whether each one works.
    Forwards {
        forwards: Vec<ForwardStateDto>,
    },
    /// `changed` is set when a different key is on record.
    HostKey {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
        changed: Option<KnownHostsLineDto>,
    },
    Auth {
        title: String,
        instructions: String,
        fields: Vec<PromptFieldDto>,
        /// Offer "Save password" with this initial state; null = don't offer.
        remember: Option<bool>,
    },
    /// The server started `rz` (`upload`: pick a file to send) or `sz`
    /// (pick a folder to save into). Answer with session_zmodem.
    Zmodem {
        upload: bool,
    },
    /// XMODEM/YMODEM/ZMODEM progress; `error` is set when it failed, `finished` when done.
    Transfer {
        file: String,
        sending: bool,
        done: u64,
        total: Option<u64>,
        finished: bool,
        error: Option<String>,
    },
    Disconnected {
        reason: Option<String>,
    },
}

impl From<linecard_proto::SessionEvent> for SessionEventDto {
    fn from(e: linecard_proto::SessionEvent) -> Self {
        use linecard_proto::{HostKeyStatus, SessionEvent as E};
        match e {
            E::Connected => SessionEventDto::Connected,
            E::Data(data) => SessionEventDto::Data { data },
            E::Title(title) => SessionEventDto::Title { title },
            E::Forwards(states) => SessionEventDto::Forwards {
                forwards: states
                    .into_iter()
                    .map(|s| ForwardStateDto {
                        label: s.label,
                        error: s.error,
                    })
                    .collect(),
            },
            E::HostKey(k) => SessionEventDto::HostKey {
                host: k.host,
                port: k.port,
                algorithm: k.algorithm,
                fingerprint: k.fingerprint,
                changed: match k.status {
                    HostKeyStatus::Unknown => None,
                    HostKeyStatus::Changed { known_hosts, line } => Some(KnownHostsLineDto {
                        path: known_hosts.display().to_string(),
                        line,
                    }),
                },
            },
            E::Auth(p) => SessionEventDto::Auth {
                title: p.title,
                instructions: p.instructions,
                fields: p
                    .fields
                    .into_iter()
                    .map(|f| PromptFieldDto {
                        label: f.label,
                        echo: f.echo,
                    })
                    .collect(),
                remember: p.remember,
            },
            E::Transfer(t) => SessionEventDto::Transfer {
                file: t.file,
                sending: t.sending,
                done: t.done,
                total: t.total,
                finished: t.result.is_some(),
                error: t.result.and_then(|r| r.err()),
            },
            E::Zmodem { upload } => SessionEventDto::Zmodem { upload },
            E::Disconnected { reason } => SessionEventDto::Disconnected { reason },
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostKeyDecisionDto {
    AcceptAndSave,
    AcceptOnce,
    Reject,
}

/// The UI's answer to a `hostKey` or `auth` event.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PromptReplyDto {
    HostKey {
        decision: HostKeyDecisionDto,
    },
    Fields {
        values: Vec<String>,
        #[serde(default)]
        remember: bool,
    },
    Cancel,
}

impl From<PromptReplyDto> for linecard_proto::PromptReply {
    fn from(r: PromptReplyDto) -> Self {
        use linecard_proto::{HostKeyDecision as D, PromptReply as R};
        match r {
            PromptReplyDto::HostKey { decision } => R::HostKey(match decision {
                HostKeyDecisionDto::AcceptAndSave => D::AcceptAndSave,
                HostKeyDecisionDto::AcceptOnce => D::AcceptOnce,
                HostKeyDecisionDto::Reject => D::Reject,
            }),
            PromptReplyDto::Fields { values, remember } => R::Fields { values, remember },
            PromptReplyDto::Cancel => R::Cancel,
        }
    }
}

#[derive(Serialize)]
pub struct SerialPortDto {
    pub name: String,
    pub description: Option<String>,
}

/// App-wide session logging defaults, as Settings shows them.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggingDto {
    pub enabled: bool,
    /// Folder (or full template); null = the default folder.
    pub folder: Option<String>,
    pub timestamps: bool,
    /// Shown as the placeholder; ignored when saving.
    #[serde(default)]
    pub default_folder: Option<String>,
}

#[derive(Serialize)]
pub struct InheritedValue {
    pub value: String,
    /// Folder path ("/DC1/Spine") or "Settings".
    pub from: String,
}

/// Values a connection inherits, shown as placeholders in the editor.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InheritedDto {
    pub username: Option<InheritedValue>,
    pub tab_color: Option<InheritedValue>,
    /// The jump host's name.
    pub jump_host: Option<InheritedValue>,
    /// "on" / "off"
    pub log: Option<InheritedValue>,
    /// The keyword-highlight profile's name.
    pub highlight: Option<InheritedValue>,
    /// The named credential's name.
    pub credential: Option<InheritedValue>,
    /// What the inherited logon actions send, e.g. "enable, terminal length 0".
    pub logon_actions: Option<InheritedValue>,
    /// Lines of scrollback, e.g. "2500".
    pub scrollback: Option<InheritedValue>,
}

/// The settings a folder passes down. Empty / null = inherit.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderSettingsDto {
    pub username: Option<String>,
    pub tab_color: Option<String>,
    pub jump_host: Option<String>,
    pub log: Option<bool>,
    pub highlight: Option<String>,
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub logon_actions: Option<Vec<LogonStep>>,
    #[serde(default)]
    pub scrollback: Option<u32>,
}

impl From<&Settings> for FolderSettingsDto {
    fn from(s: &Settings) -> Self {
        FolderSettingsDto {
            username: s.username.clone(),
            tab_color: s.tab_color.clone(),
            jump_host: s.jump_host.clone(),
            log: s.log_enabled,
            highlight: s.highlight_rules.clone(),
            credential: s.credential_id.clone(),
            logon_actions: s.logon_actions.clone(),
            scrollback: s.scrollback_lines,
        }
    }
}

impl FolderSettingsDto {
    pub fn apply_to(&self, s: &mut Settings) {
        s.username = non_empty(&self.username);
        s.tab_color = non_empty(&self.tab_color);
        s.jump_host = non_empty(&self.jump_host);
        s.log_enabled = self.log;
        s.highlight_rules = non_empty(&self.highlight);
        s.credential_id = non_empty(&self.credential);
        s.logon_actions = self.logon_actions.as_deref().map(clean_steps);
        s.scrollback_lines = self.scrollback.map(clamp_scrollback);
    }
}

/// Fewest and most lines of scrollback a terminal can be set to keep.
pub const SCROLLBACK_RANGE: std::ops::RangeInclusive<u32> = 0..=100_000;
/// Scrollback when nothing sets it.
pub const SCROLLBACK_DEFAULT: u32 = 2500;

pub fn clamp_scrollback(lines: u32) -> u32 {
    lines.clamp(*SCROLLBACK_RANGE.start(), *SCROLLBACK_RANGE.end())
}

/// A shell this computer can open in a tab.
#[derive(Clone, Serialize)]
pub struct LocalShellDto {
    pub id: String,
    pub name: String,
}

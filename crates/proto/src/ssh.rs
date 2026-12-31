//! SSH (RFC 4251–4254) on top of `russh`.
//!
//! The session runs as a task on the caller's tokio runtime. [`SshSession`]
//! itself is a pair of channel senders, so `write` / `resize` / `reply` /
//! `close` never block the UI thread. Anything that needs the user (host key
//! decisions, passwords, keyboard-interactive prompts) goes out as a
//! [`SessionEvent`] and the task waits for the matching [`PromptReply`].
//!
//! Authentication order follows OpenSSH: the agent (Windows OpenSSH agent,
//! then Pageant), unencrypted identity files, keyboard-interactive, password.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{cipher, kex, mac, ChannelMsg, Disconnect, MethodKind, MethodSet, Preferred};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::forward::{self, ForwardState, Opener, RemoteForwards, Tunnel};
use crate::{
    AuthPrompt, ConnectionKind, Credentials, EventSink, ForwardKind, HostKeyDecision, HostKeyPrompt, HostKeyStatus,
    PromptField, PromptReply, Session, SessionEvent, SshOptions, TerminalTarget,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Interactive attempts before giving up, as OpenSSH does.
const AUTH_ATTEMPTS: usize = 3;

enum Cmd {
    Data(Vec<u8>),
    Resize(u16, u16),
    Close,
}

/// A live SSH shell. Dropping it closes the connection.
pub struct SshSession {
    cmds: UnboundedSender<Cmd>,
    replies: UnboundedSender<PromptReply>,
}

impl SshSession {
    /// Start connecting in the background. Must be called inside a tokio
    /// runtime; progress arrives as events.
    pub fn connect(target: &TerminalTarget, opts: &SshOptions, events: EventSink) -> io::Result<Self> {
        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| io::Error::other("SSH sessions must be started inside a tokio runtime"))?;
        let (cmd_tx, cmd_rx) = unbounded_channel();
        let (reply_tx, reply_rx) = unbounded_channel();
        let ui = Ui {
            events: Arc::new(Mutex::new(events)),
            replies: Arc::new(tokio::sync::Mutex::new(reply_rx)),
        };
        let target = target.clone();
        let opts = Arc::new(opts.clone());
        rt.spawn(async move {
            let reason = match run(target, opts, ui.clone(), cmd_rx).await {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            };
            ui.emit(SessionEvent::Disconnected { reason });
        });
        Ok(SshSession {
            cmds: cmd_tx,
            replies: reply_tx,
        })
    }

    fn send(&self, cmd: Cmd) -> io::Result<()> {
        self.cmds
            .send(cmd)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "session closed"))
    }
}

impl Session for SshSession {
    fn kind(&self) -> ConnectionKind {
        ConnectionKind::Ssh
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.send(Cmd::Data(data.to_vec()))
    }

    fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        self.send(Cmd::Resize(cols, rows))
    }

    fn reply(&mut self, reply: PromptReply) -> io::Result<()> {
        self.replies
            .send(reply)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "session closed"))
    }

    fn close(&mut self) -> io::Result<()> {
        // Also release a task waiting on a prompt.
        let _ = self.replies.send(PromptReply::Cancel);
        let _ = self.cmds.send(Cmd::Close);
        Ok(())
    }
}

// ---- errors ------------------------------------------------------------------

#[derive(Debug)]
enum Failure {
    /// The user closed a prompt or the tab.
    Canceled,
    Msg(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Canceled => write!(f, "canceled"),
            Failure::Msg(m) => write!(f, "{m}"),
        }
    }
}

impl From<russh::Error> for Failure {
    fn from(e: russh::Error) -> Self {
        Failure::Msg(match e {
            russh::Error::UnknownKey => "host key not accepted".into(),
            // Usually old gear; naming what it offers tells the user what to enable.
            russh::Error::NoCommonAlgo { kind, theirs, .. } => format!(
                "no common {} algorithm; the server offers: {}",
                format!("{kind:?}").to_lowercase(),
                theirs.join(", ")
            ),
            russh::Error::IO(io) => io.to_string(),
            other => other.to_string(),
        })
    }
}

/// Old gear that shares no algorithm with us just closes the connection, which
/// reads as a bare "early eof". Say what that usually means instead.
fn hung_up_in_handshake(f: Failure, host: &str) -> Failure {
    match f {
        Failure::Msg(m) if m == "early eof" => Failure::Msg(format!(
            "{host} closed the connection during the SSH handshake. Older switches and routers do this \
             when they share no key exchange method or cipher with Linecard, or when an access list on the \
             SSH (vty) lines doesn't allow this computer."
        )),
        other => other,
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::Msg(e.to_string())
    }
}

// ---- talking to the UI ---------------------------------------------------------

struct Answer {
    values: Vec<String>,
    remember: bool,
}

#[derive(Clone)]
struct Ui {
    events: Arc<Mutex<EventSink>>,
    replies: Arc<tokio::sync::Mutex<UnboundedReceiver<PromptReply>>>,
}

impl Ui {
    fn emit(&self, e: SessionEvent) {
        if let Ok(mut sink) = self.events.lock() {
            sink(e);
        }
    }

    /// Show server text (banners, notices) in the terminal.
    fn print(&self, text: &str) {
        let crlf = text.replace("\r\n", "\n").replace('\n', "\r\n");
        self.emit(SessionEvent::Data(crlf.into_bytes()));
    }

    async fn next_reply(&self) -> PromptReply {
        self.replies.lock().await.recv().await.unwrap_or(PromptReply::Cancel)
    }

    async fn host_key(&self, prompt: HostKeyPrompt) -> HostKeyDecision {
        self.emit(SessionEvent::HostKey(prompt));
        loop {
            match self.next_reply().await {
                PromptReply::HostKey(d) => return d,
                PromptReply::Cancel => return HostKeyDecision::Reject,
                PromptReply::Fields { .. } => {} // stale answer to an earlier prompt
            }
        }
    }

    async fn ask(&self, prompt: AuthPrompt) -> Result<Answer, Failure> {
        let n = prompt.fields.len();
        self.emit(SessionEvent::Auth(prompt));
        loop {
            match self.next_reply().await {
                PromptReply::Fields { mut values, remember } => {
                    values.resize(n, String::new());
                    return Ok(Answer { values, remember });
                }
                PromptReply::Cancel => return Err(Failure::Canceled),
                PromptReply::HostKey(_) => {}
            }
        }
    }
}

// ---- host keys ---------------------------------------------------------------

enum Known {
    Match,
    Changed { path: PathBuf, line: usize },
    Unknown,
}

/// A match in any known_hosts file wins: after the user replaces a changed
/// key, Linecard's file matches even if `~/.ssh/known_hosts` still has the
/// old one.
fn lookup(host: &str, port: u16, key: &PublicKey, opts: &SshOptions) -> Known {
    let mut changed = None;
    for path in std::iter::once(&opts.known_hosts).chain(&opts.extra_known_hosts) {
        match keys::check_known_hosts_path(host, port, key, path) {
            Ok(true) => return Known::Match,
            Ok(false) => {}
            Err(keys::Error::KeyChanged { line }) => {
                changed.get_or_insert_with(|| Known::Changed {
                    path: path.clone(),
                    line: real_line(path, line),
                });
            }
            Err(_) => {} // missing or unreadable file
        }
    }
    changed.unwrap_or(Known::Unknown)
}

/// russh numbers known_hosts lines without counting `#` comments; turn its
/// number into the real line, which is what the user sees and can look up.
fn real_line(path: &Path, russh_line: usize) -> usize {
    let Ok(text) = std::fs::read_to_string(path) else {
        return russh_line;
    };
    let mut counted = 0;
    for (i, l) in text.split_inclusive('\n').enumerate() {
        if !l.starts_with('#') {
            counted += 1;
            if counted == russh_line {
                return i + 1;
            }
        }
    }
    russh_line
}

/// Whether a known_hosts host pattern (plain or `|1|salt|hash`) names `host_port`.
fn names_host(pattern: &str, host_port: &str) -> bool {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let Some(hashed) = pattern.strip_prefix("|1|") else {
        return pattern == host_port;
    };
    let Some((salt, hash)) = hashed.split_once('|') else {
        return false;
    };
    let (Ok(salt), Ok(hash)) = (STANDARD.decode(salt), STANDARD.decode(hash)) else {
        return false;
    };
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &salt);
    ring::hmac::verify(&key, host_port.as_bytes(), &hash).is_ok()
}

/// Forget the keys recorded for `host`:`port` that `key` replaces (same
/// algorithm, different key). Only that host's name is taken off a line that
/// names others too; comments, other lines and line endings stay as they were.
/// The new file is written beside the old one and renamed over it, so a crash
/// can't leave it half-written.
fn forget_replaced_keys(path: &Path, host: &str, port: u16, key: &PublicKey) -> io::Result<()> {
    let host_port = if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    };
    // Through a symlink (a dotfiles repo, say), edit the file it points to.
    let path = std::fs::canonicalize(path)?;
    let text = std::fs::read_to_string(&path)?;
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        // The same fields russh reads: hosts, algorithm, key.
        let mut fields = body.split(' ');
        let (Some(hosts), Some(_), Some(recorded)) = (fields.next(), fields.next(), fields.next()) else {
            out.push_str(line);
            continue;
        };
        let replaced = !body.starts_with('#')
            && keys::parse_public_key_base64(recorded).is_ok_and(|r| r.algorithm() == key.algorithm() && r != *key);
        let (named, others): (Vec<&str>, Vec<&str>) =
            hosts.split(',').partition(|p| replaced && names_host(p, &host_port));
        if named.is_empty() {
            out.push_str(line);
        } else {
            changed = true;
            if !others.is_empty() {
                out.push_str(&others.join(","));
                out.push_str(&line[hosts.len()..]);
            }
        }
    }
    if !changed {
        return Ok(());
    }
    let mut tmp = path.clone().into_os_string();
    tmp.push(".linecard-tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, out)?;
    if let Ok(meta) = std::fs::metadata(&path) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

pub(crate) struct Client {
    host: String,
    port: u16,
    ui: Ui,
    opts: Arc<SshOptions>,
    /// Where connections to our remote forwards go (target hop only).
    remote: RemoteForwards,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        // Dropping `reply` rejects connections to ports we didn't ask for.
        if let Some((host, port)) = self.remote.get(connected_port) {
            reply.accept().await;
            tokio::spawn(forward::deliver(Box::new(channel.into_stream()), host, port));
        }
        Ok(())
    }

    async fn auth_banner(&mut self, banner: &str, _session: &mut client::Session) -> Result<(), Self::Error> {
        self.ui.print(banner);
        Ok(())
    }

    async fn check_server_key(&mut self, server_key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let key = match server_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(cert) => PublicKey::new(cert.public_key().clone(), ""),
        };
        let status = match lookup(&self.host, self.port, &key, &self.opts) {
            Known::Match => return Ok(true),
            Known::Unknown => HostKeyStatus::Unknown,
            Known::Changed { path, line } => HostKeyStatus::Changed {
                known_hosts: path,
                line,
            },
        };
        let prompt = HostKeyPrompt {
            host: self.host.clone(),
            port: self.port,
            algorithm: key.algorithm().to_string(),
            fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
            status: status.clone(),
        };
        match self.ui.host_key(prompt).await {
            HostKeyDecision::Reject => Ok(false),
            HostKeyDecision::AcceptOnce => Ok(true),
            HostKeyDecision::AcceptAndSave => {
                let ours = &self.opts.known_hosts;
                let saved = (|| -> Result<(), keys::Error> {
                    if let HostKeyStatus::Changed { known_hosts, .. } = &status {
                        if known_hosts == ours {
                            forget_replaced_keys(ours, &self.host, self.port, &key)?;
                        }
                    }
                    keys::known_hosts::learn_known_hosts_path(&self.host, self.port, &key, ours)
                })();
                if let Err(e) = saved {
                    // Still connect; the user will just be asked again next time.
                    self.ui
                        .print(&format!("\x1b[33mCould not save the host key: {e}\x1b[0m\n"));
                }
                Ok(true)
            }
        }
    }
}

/// Modern algorithms first. The legacy ones that older switches, routers and
/// console servers still require come last, so they are only negotiated when
/// the server offers nothing better.
fn preferred() -> Preferred {
    let mut kex_order = Preferred::DEFAULT.kex.to_vec();
    // russh's defaults have no DH groups above 14; some hardened servers offer only those.
    let big_groups = [
        kex::DH_G18_SHA512,
        kex::DH_G17_SHA512,
        kex::DH_G16_SHA512,
        kex::DH_G15_SHA512,
    ];
    let at = kex_order
        .iter()
        .position(|k| *k == kex::DH_G14_SHA256)
        .unwrap_or(kex_order.len());
    kex_order.splice(at..at, big_groups);
    // group1 and 3des-cbc are all that many Catalyst 2960/3560/3750 IOS 12.2
    // releases speak. group14 goes before group exchange: those switches
    // offer both, and hang up when asked for a group they don't have.
    kex_order.extend([kex::DH_G14_SHA1, kex::DH_GEX_SHA1, kex::DH_G1_SHA1]);
    let mut ciphers = Preferred::DEFAULT.cipher.to_vec();
    ciphers.extend([
        cipher::AES_256_CBC,
        cipher::AES_192_CBC,
        cipher::AES_128_CBC,
        cipher::TRIPLE_DES_CBC,
    ]);
    let mut macs = Preferred::DEFAULT.mac.to_vec();
    macs.extend([mac::HMAC_SHA1_ETM, mac::HMAC_SHA1]);
    Preferred {
        kex: Cow::Owned(kex_order),
        cipher: Cow::Owned(ciphers),
        mac: Cow::Owned(macs),
        ..Preferred::DEFAULT
    }
}

// ---- the session task ----------------------------------------------------------

/// Resolves when the tab is closed; input typed before the shell is up is dropped.
async fn until_closed(cmds: &mut UnboundedReceiver<Cmd>) {
    while let Some(cmd) = cmds.recv().await {
        if matches!(cmd, Cmd::Close) {
            return;
        }
    }
}

fn config_for(t: &TerminalTarget) -> Arc<client::Config> {
    let mut config = client::Config::default();
    config.preferred = preferred();
    config.keepalive_interval = t
        .keepalive_secs
        .filter(|s| *s > 0)
        .map(|s| Duration::from_secs(s.into()));
    config.keepalive_max = 3;
    config.inactivity_timeout = None;
    config.nodelay = true;
    config.gex = gex_params();
    Arc::new(config)
}

/// Group exchange asks for a 2048-bit group, taking up to 8192. russh's
/// default (at least 3072, ideally 8192) is more than older Cisco IOS has, and
/// it closes the connection rather than offer something smaller; so does a
/// preferred size above what it has, even with 2048 allowed.
fn gex_params() -> client::GexParams {
    client::GexParams::new(2048, 2048, 8192).unwrap_or_default()
}

/// Connect and log in to `target`, through its jump hosts if it has any
/// (outermost first; each hop is tunneled through the previous one with
/// direct-tcpip, like OpenSSH's ProxyJump). Every hop checks its own host
/// key and asks for its own credentials.
async fn reach(
    target: &TerminalTarget,
    opts: &Arc<SshOptions>,
    ui: &Ui,
    remote: &RemoteForwards,
) -> Result<(Handle<Client>, Vec<Handle<Client>>), Failure> {
    let mut chain = vec![target];
    while let Some(j) = &chain.last().unwrap().jump {
        if chain.len() > 8 {
            return Err(Failure::Msg("too many jump hosts (is there a loop?)".into()));
        }
        chain.push(j);
    }
    chain.reverse();

    let mut jumps: Vec<Handle<Client>> = Vec::new();
    for (i, hop) in chain.iter().enumerate() {
        let handler = Client {
            host: hop.host.clone(),
            port: hop.port,
            ui: ui.clone(),
            opts: opts.clone(),
            remote: if i + 1 == chain.len() {
                remote.clone()
            } else {
                RemoteForwards::default()
            },
        };
        let connecting = async {
            match jumps.last() {
                None => Ok(client::connect(config_for(hop), (hop.host.as_str(), hop.port), handler).await?),
                Some(via) => {
                    let tunnel = via
                        .channel_open_direct_tcpip(hop.host.as_str(), hop.port.into(), "127.0.0.1", 0)
                        .await
                        .map_err(|e| Failure::Msg(format!("jump host could not reach {}: {e}", hop.host)))?;
                    Ok::<_, Failure>(client::connect_stream(config_for(hop), tunnel.into_stream(), handler).await?)
                }
            }
        };
        let mut handle = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
            .await
            .map_err(|_| Failure::Msg(format!("timed out connecting to {}", hop.host)))?
            .map_err(|f| hung_up_in_handshake(f, &hop.host))?;
        authenticate(&mut handle, hop, opts, ui).await?;
        if i + 1 < chain.len() {
            ui.print(&format!("\x1b[2mVia jump host {}…\x1b[0m\n", hop.host));
        }
        jumps.push(handle);
    }
    let last = jumps.pop().expect("chain has at least the target");
    Ok((last, jumps))
}

/// Log in to `target` (through its jump hosts) without opening a shell: for
/// subsystems such as SFTP. Returns the target's handle and the earlier hops,
/// which must stay alive as long as the handle is used.
pub(crate) async fn login(
    target: &TerminalTarget,
    opts: &SshOptions,
    events: EventSink,
    replies: SharedReplies,
) -> io::Result<(Handle<Client>, Vec<Handle<Client>>)> {
    let ui = Ui {
        events: Arc::new(Mutex::new(events)),
        replies,
    };
    reach(target, &Arc::new(opts.clone()), &ui, &RemoteForwards::default())
        .await
        .map_err(|f| io::Error::other(f.to_string()))
}

/// Prompt answers shared with the session that owns them, so a jump host's
/// password or host key prompt can be answered through the same channel.
pub type SharedReplies = Arc<tokio::sync::Mutex<UnboundedReceiver<PromptReply>>>;

/// A logged-in chain of SSH jump hosts that can open TCP connections from its
/// last hop (direct-tcpip). VNC and RDP use it to reach hosts behind a
/// bastion. Dropping it closes the tunnels.
pub struct JumpChain {
    last: Handle<Client>,
    _earlier: Vec<Handle<Client>>,
}

impl JumpChain {
    /// Log in through `jump` and the hops before it. Host-key and credential
    /// prompts go to `events` and are answered on `replies`.
    pub async fn open(
        jump: &TerminalTarget,
        opts: &SshOptions,
        events: EventSink,
        replies: SharedReplies,
    ) -> io::Result<Self> {
        let ui = Ui {
            events: Arc::new(Mutex::new(events)),
            replies,
        };
        let (last, earlier) = reach(jump, &Arc::new(opts.clone()), &ui, &RemoteForwards::default())
            .await
            .map_err(|f| io::Error::other(f.to_string()))?;
        Ok(JumpChain {
            last,
            _earlier: earlier,
        })
    }

    /// A TCP connection to `host:port` as seen from the last jump host.
    pub async fn connect(&self, host: &str, port: u16) -> io::Result<russh::ChannelStream<client::Msg>> {
        let channel = tokio::time::timeout(
            CONNECT_TIMEOUT,
            self.last.channel_open_direct_tcpip(host, port.into(), "127.0.0.1", 0),
        )
        .await
        .map_err(|_| io::Error::other(format!("timed out connecting to {host}")))?
        .map_err(|e| io::Error::other(format!("jump host could not reach {host}: {e}")))?;
        Ok(channel.into_stream())
    }
}

async fn run(
    target: TerminalTarget,
    opts: Arc<SshOptions>,
    ui: Ui,
    mut cmds: UnboundedReceiver<Cmd>,
) -> Result<(), Failure> {
    // `_jumps` keeps the jump-host sessions (and so the tunnel) alive.
    let remote = RemoteForwards::default();
    let (handle, _jumps) = tokio::select! {
        r = reach(&target, &opts, &ui, &remote) => r?,
        _ = until_closed(&mut cmds) => return Err(Failure::Canceled),
    };
    let handle = Arc::new(handle);

    let channel = handle.channel_open_session().await?;
    channel
        .request_pty(
            false,
            &target.term_type,
            target.cols.into(),
            target.rows.into(),
            0,
            0,
            &[],
        )
        .await?;
    channel.request_shell(false).await?;
    ui.emit(SessionEvent::Connected);
    // Listeners stop when this is dropped (the session ends).
    let (_stop, stop) = tokio::sync::watch::channel(false);
    start_forwards(&target, &handle, &remote, stop, &ui).await;

    let (mut reader, writer) = channel.split();
    loop {
        tokio::select! {
            msg = reader.wait() => match msg {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    ui.emit(SessionEvent::Data(data.to_vec()));
                }
                Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            },
            cmd = cmds.recv() => match cmd {
                Some(Cmd::Data(d)) => writer.data(&d[..]).await?,
                Some(Cmd::Resize(cols, rows)) => writer.window_change(cols.into(), rows.into(), 0, 0).await?,
                Some(Cmd::Close) | None => {
                    let _ = writer.close().await;
                    break;
                }
            },
        }
    }
    let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
    Ok(())
}

/// Start the target's port forwards and report how each one went.
async fn start_forwards(
    target: &TerminalTarget,
    handle: &Arc<Handle<Client>>,
    remote: &RemoteForwards,
    stop: tokio::sync::watch::Receiver<bool>,
    ui: &Ui,
) {
    if target.forwards.is_empty() {
        return;
    }
    let opener: Opener = {
        let handle = handle.clone();
        Arc::new(move |host: String, port: u16, from: String, from_port: u16| {
            let handle = handle.clone();
            Box::pin(async move {
                let ch = handle
                    .channel_open_direct_tcpip(host, port.into(), from, from_port.into())
                    .await
                    .map_err(io::Error::other)?;
                Ok(Box::new(ch.into_stream()) as Tunnel)
            })
        })
    };
    let mut states = Vec::new();
    for fwd in &target.forwards {
        let error = match fwd.problem() {
            Some(p) => Some(p),
            None => match fwd.kind {
                ForwardKind::Local | ForwardKind::Dynamic => forward::listen(fwd.clone(), opener.clone(), stop.clone())
                    .await
                    .err()
                    .map(|e| format!("can't listen on {}:{}: {e}", fwd.bind(), fwd.bind_port)),
                ForwardKind::Remote => match handle.tcpip_forward(fwd.bind(), fwd.bind_port.into()).await {
                    Ok(given) => {
                        let port = if fwd.bind_port == 0 {
                            given
                        } else {
                            fwd.bind_port.into()
                        };
                        remote.add(port, fwd.host.clone(), fwd.port);
                        None
                    }
                    Err(e) => Some(format!("the server refused: {e}")),
                },
            },
        };
        match &error {
            None => ui.print(&format!("\x1b[2mForwarding {}\x1b[0m\n", fwd.label())),
            Some(e) => ui.print(&format!("\x1b[33mPort forward {} failed: {e}\x1b[0m\n", fwd.label())),
        }
        states.push(ForwardState {
            label: fwd.label(),
            error,
        });
    }
    ui.emit(SessionEvent::Forwards(states));
}

// ---- authentication ------------------------------------------------------------

/// Outcome of one method: in, or the methods the server will still take.
type Step = Result<(), MethodSet>;

fn step(r: client::AuthResult) -> Step {
    match r {
        client::AuthResult::Success => Ok(()),
        client::AuthResult::Failure { remaining_methods, .. } => Err(remaining_methods),
    }
}

async fn authenticate(
    h: &mut Handle<Client>,
    target: &TerminalTarget,
    opts: &SshOptions,
    ui: &Ui,
) -> Result<(), Failure> {
    let user = match target.username.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => u.to_string(),
        None => {
            let prompt = AuthPrompt {
                title: format!("Log in to {}", target.host),
                instructions: String::new(),
                fields: vec![PromptField {
                    label: "Username".into(),
                    echo: true,
                }],
                remember: None,
            };
            ui.ask(prompt).await?.values.remove(0)
        }
    };

    let mut methods = match step(h.authenticate_none(&user).await?) {
        Ok(()) => return Ok(()),
        Err(m) => m,
    };

    if methods.contains(&MethodKind::PublicKey) {
        if opts.use_agent && agent_auth(h, &user).await? {
            return Ok(());
        }
        for path in &opts.identity_files {
            let Some(key) = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| keys::PrivateKey::from_openssh(text).ok())
            else {
                continue; // missing or not an OpenSSH key
            };
            let hash = if key.algorithm().is_rsa() {
                h.best_supported_rsa_hash().await?.flatten()
            } else {
                None
            };
            let result = if key.is_encrypted() {
                // Offer the public half; only if the server would accept it
                // does the signer ask for the passphrase.
                let public = key.public_key().clone();
                let mut signer = LockedKey {
                    key,
                    label: path
                        .file_name()
                        .map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned()),
                    slot: format!("keyfile:{}", path.display()),
                    ui: ui.clone(),
                    creds: opts.credentials.clone(),
                };
                match h.authenticate_publickey_with(&user, public, hash, &mut signer).await {
                    Ok(r) => step(r),
                    Err(_) => continue, // skipped, or the passphrase never matched
                }
            } else {
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                step(h.authenticate_publickey(&user, key).await?)
            };
            match result {
                Ok(()) => return Ok(()),
                Err(m) => methods = m,
            }
        }
    }

    let who = format!("{user}@{}", target.host);
    let mut pw = Passwords {
        creds: opts.credentials.as_deref(),
        key: target
            .credential_key
            .clone()
            .unwrap_or_else(|| format!("ssh:{user}@{}:{}", target.host, target.port)),
        label: who.clone(),
        saved: None,
        had_saved: false,
        typed: None,
    };
    pw.saved = pw.creds.and_then(|c| c.password(&pw.key));
    pw.had_saved = pw.saved.is_some();

    let mut denied = 0;
    // Keyboard-interactive that fails without asking anything (see below).
    let mut ki_refused = false;
    while denied < AUTH_ATTEMPTS {
        let used_saved = pw.saved.is_some();
        let result = if methods.contains(&MethodKind::KeyboardInteractive) && !ki_refused {
            let (result, asked) = keyboard_interactive(h, &user, &who, ui, &mut pw).await?;
            if result.is_err() && !asked {
                // The server turned the login down before asking for a
                // password: usually a lockout after failed logins (PAM
                // faillock), sometimes a user not allowed in. Trying again
                // can't help and may extend a lockout, so say so and stop,
                // unless plain password login is also on offer.
                ki_refused = true;
                if let Err(m) = result {
                    methods = m;
                }
                if methods.contains(&MethodKind::Password) {
                    continue;
                }
                return Err(refused_without_asking(&who));
            }
            result
        } else if methods.contains(&MethodKind::Password) {
            let password = match pw.saved.take() {
                Some(p) => p,
                None => {
                    let prompt = AuthPrompt {
                        title: format!("Password for {who}"),
                        instructions: String::new(),
                        fields: vec![PromptField {
                            label: "Password".into(),
                            echo: false,
                        }],
                        remember: pw.offer(),
                    };
                    let a = ui.ask(prompt).await?;
                    let p = a.values.into_iter().next().unwrap_or_default();
                    pw.typed = Some((p.clone(), a.remember));
                    p
                }
            };
            step(h.authenticate_password(&user, password).await?)
        } else {
            break;
        };
        match result {
            Ok(()) => {
                pw.keep();
                return Ok(());
            }
            Err(m) => methods = m,
        }
        if used_saved && pw.saved.is_none() && pw.typed.is_none() {
            ui.print("\x1b[2mSaved password was not accepted\x1b[0m\n");
        } else {
            denied += 1;
            ui.print("\x1b[31mAccess denied\x1b[0m\n");
        }
        pw.typed = None;
    }
    Err(Failure::Msg(format!("authentication failed for {who}")))
}

fn refused_without_asking(who: &str) -> Failure {
    Failure::Msg(format!(
        "{who}: the server refused the login without asking for a password. After several wrong \
         passwords many servers lock the account for a while (often 10 to 15 minutes), so wait \
         and try again; each attempt during a lockout can restart it."
    ))
}

/// A passphrase-protected key file, unlocked only when the server has said it
/// would accept the key (so password-only devices never ask for it).
struct LockedKey {
    key: keys::PrivateKey,
    /// File name shown in the prompt, e.g. "id_ed25519".
    label: String,
    /// Saved-passphrase slot.
    slot: String,
    ui: Ui,
    creds: Option<Arc<dyn Credentials>>,
}

#[derive(Debug)]
enum KeyError {
    Send,
    /// Canceled, wrong passphrase three times, or signing failed.
    Skipped,
}

impl From<russh::SendError> for KeyError {
    fn from(_: russh::SendError) -> Self {
        KeyError::Send
    }
}

impl LockedKey {
    async fn unlock(&self) -> Option<keys::PrivateKey> {
        if let Some(saved) = self.creds.as_ref().and_then(|c| c.password(&self.slot)) {
            if let Ok(k) = self.key.decrypt(saved) {
                return Some(k);
            }
        }
        for attempt in 0..AUTH_ATTEMPTS {
            let prompt = AuthPrompt {
                title: format!("Passphrase for {}", self.label),
                instructions: if attempt == 0 {
                    "The server accepts this key. Cancel to log in another way.".into()
                } else {
                    "Wrong passphrase, try again.".into()
                },
                fields: vec![PromptField {
                    label: "Passphrase".into(),
                    echo: false,
                }],
                remember: self.creds.as_ref().map(|_| false),
            };
            let answer = self.ui.ask(prompt).await.ok()?;
            let passphrase = answer.values.into_iter().next().unwrap_or_default();
            if let Ok(k) = self.key.decrypt(&passphrase) {
                if let (true, Some(c)) = (answer.remember, &self.creds) {
                    c.save_password(&self.slot, &format!("key {}", self.label), &passphrase);
                }
                return Some(k);
            }
        }
        None
    }
}

/// Sign `data` the way russh's own key auth does, appending the encoded
/// signature (russh keeps its helper private).
fn sign(key: &PrivateKeyWithHashAlg, data: &[u8]) -> Option<Vec<u8>> {
    use russh::keys::signature::Signer as _;
    use russh::keys::ssh_encoding::Encode;
    use russh::keys::ssh_key::private::KeypairData;
    let sig = match key.key_data() {
        KeypairData::Rsa(rsa) => {
            let keys::Algorithm::Rsa { hash } = key.algorithm() else {
                return None;
            };
            (rsa, hash).try_sign(data).ok()?
        }
        keypair => keypair.try_sign(data).ok()?,
    };
    sig.encode_vec().ok()
}

impl russh::Signer for LockedKey {
    type Error = KeyError;

    async fn auth_sign(
        &mut self,
        _key: &keys::agent::AgentIdentity,
        hash_alg: Option<HashAlg>,
        mut to_sign: Vec<u8>,
    ) -> Result<Vec<u8>, Self::Error> {
        use russh::keys::ssh_encoding::Encode;
        let unlocked = self.unlock().await.ok_or(KeyError::Skipped)?;
        let key = PrivateKeyWithHashAlg::new(Arc::new(unlocked), hash_alg);
        let sig = sign(&key, &to_sign).ok_or(KeyError::Skipped)?;
        sig.as_slice().encode(&mut to_sign).map_err(|_| KeyError::Skipped)?;
        Ok(to_sign)
    }
}

/// The saved-password slot for one login: tried once, silently, before
/// asking; a password the user types is saved only if they ticked the box.
struct Passwords<'a> {
    creds: Option<&'a dyn Credentials>,
    key: String,
    label: String,
    /// Saved password not yet tried.
    saved: Option<String>,
    had_saved: bool,
    /// Last typed password and its "Save password" choice.
    typed: Option<(String, bool)>,
}

impl Passwords<'_> {
    /// Checkbox state to offer: ticked if a saved one exists (so a changed
    /// password updates it), absent when there's nowhere to save.
    fn offer(&self) -> Option<bool> {
        self.creds.map(|_| self.had_saved)
    }

    /// Login succeeded: save what was typed, if asked to.
    fn keep(&self) {
        if let (Some(creds), Some((p, true))) = (self.creds, &self.typed) {
            creds.save_password(&self.key, &self.label, p);
        }
    }
}

/// Network gear usually prompts this way ("Password:", sometimes a token).
/// A lone secret prompt is treated as the password: answered from the
/// saved one first, and offered for saving. Also returns whether the server
/// asked anything at all.
async fn keyboard_interactive(
    h: &mut Handle<Client>,
    user: &str,
    who: &str,
    ui: &Ui,
    pw: &mut Passwords<'_>,
) -> Result<(Step, bool), Failure> {
    let mut reply = h.authenticate_keyboard_interactive_start(user, None).await?;
    let mut asked = false;
    loop {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok((Ok(()), asked)),
            KeyboardInteractiveAuthResponse::Failure { remaining_methods, .. } => {
                return Ok((Err(remaining_methods), asked))
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                asked |= !prompts.is_empty();
                let is_password = prompts.len() == 1 && !prompts[0].echo;
                let answers = if prompts.is_empty() {
                    Vec::new()
                } else if let (true, Some(saved)) = (is_password, pw.saved.take()) {
                    vec![saved]
                } else {
                    let prompt = AuthPrompt {
                        title: if name.trim().is_empty() {
                            format!("Log in to {who}")
                        } else {
                            name
                        },
                        instructions,
                        fields: prompts
                            .into_iter()
                            .map(|p| PromptField {
                                label: p.prompt.trim().trim_end_matches(':').to_string(),
                                echo: p.echo,
                            })
                            .collect(),
                        remember: if is_password { pw.offer() } else { None },
                    };
                    let a = ui.ask(prompt).await?;
                    if is_password {
                        pw.typed = a.values.first().map(|p| (p.clone(), a.remember));
                    }
                    a.values
                };
                reply = h.authenticate_keyboard_interactive_respond(answers).await?;
            }
        }
    }
}

async fn with_agent<S>(h: &mut Handle<Client>, user: &str, mut agent: AgentClient<S>) -> Result<bool, Failure>
where
    S: AgentStream + Unpin + Send + 'static,
{
    let Ok(identities) = agent.request_identities().await else {
        return Ok(false);
    };
    for id in identities {
        let key = id.public_key().into_owned();
        let hash = if key.algorithm().is_rsa() {
            h.best_supported_rsa_hash().await?.flatten()
        } else {
            None
        };
        match h.authenticate_publickey_with(user, key, hash, &mut agent).await {
            Ok(r) if r.success() => return Ok(true),
            Ok(_) => {}
            Err(_) => return Ok(false), // agent went away or refused to sign
        }
    }
    Ok(false)
}

#[cfg(windows)]
async fn agent_auth(h: &mut Handle<Client>, user: &str) -> Result<bool, Failure> {
    if let Ok(agent) = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
        if with_agent(h, user, agent).await? {
            return Ok(true);
        }
    }
    match AgentClient::connect_pageant().await {
        Ok(agent) => with_agent(h, user, agent).await,
        Err(_) => Ok(false),
    }
}

#[cfg(not(windows))]
async fn agent_auth(h: &mut Handle<Client>, user: &str) -> Result<bool, Failure> {
    match AgentClient::connect_env().await {
        Ok(agent) => with_agent(h, user, agent).await,
        Err(_) => Ok(false),
    }
}

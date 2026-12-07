use std::collections::{BTreeMap, HashSet};
use std::fmt;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::{ConnectionKind, Endpoint, ObjectId, Resolved, Settings, Source};

/// How a folder (or the top level) orders what it holds. Folders always come
/// before connections; this orders each group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize), serde(rename_all = "lowercase"))]
pub enum SortMode {
    /// Alphabetical, ignoring case. The default, and what data written
    /// before sort modes existed gets.
    #[default]
    Name,
    /// The order the user arranged by dragging (each item's `order`).
    Custom,
}

impl SortMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SortMode::Name => "name",
            SortMode::Custom => "custom",
        }
    }

    /// Read a stored value. Anything unknown (say, a mode added by a newer
    /// version) falls back to `Name`.
    pub fn parse(s: &str) -> SortMode {
        match s {
            "custom" => SortMode::Custom,
            _ => SortMode::Name,
        }
    }
}

/// Order for name sorting: ignoring case, with runs of digits compared as
/// numbers ("sw2" before "sw10"), then exact, so it is stable.
fn by_name(a: &str, b: &str) -> std::cmp::Ordering {
    natural(&a.to_lowercase(), &b.to_lowercase()).then_with(|| a.cmp(b))
}

fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut a, mut b) = (a, b);
    loop {
        let (Some(ca), Some(cb)) = (a.chars().next(), b.chars().next()) else {
            return a.len().cmp(&b.len());
        };
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let split = |s: &str| s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
            let (na, ra) = a.split_at(split(a));
            let (nb, rb) = b.split_at(split(b));
            let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
            let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
            if ord != Ordering::Equal {
                return ord;
            }
            (a, b) = (ra, rb);
        } else {
            if ca != cb {
                return ca.cmp(&cb);
            }
            (a, b) = (&a[ca.len_utf8()..], &b[cb.len_utf8()..]);
        }
    }
}

/// Sort siblings for display under `mode`; ties end on the id so the order
/// is the same on every device.
fn sort_siblings<T>(v: &mut [&T], mode: SortMode, key: impl Fn(&T) -> (&str, f64, &str)) {
    v.sort_by(|a, b| {
        let (an, ao, aid) = key(a);
        let (bn, bo, bid) = key(b);
        let order = match mode {
            SortMode::Name => std::cmp::Ordering::Equal,
            SortMode::Custom => ao.total_cmp(&bo),
        };
        order.then_with(|| by_name(an, bn)).then_with(|| aid.cmp(bid))
    });
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Folder {
    pub id: ObjectId,
    pub name: String,
    /// `None` = top level.
    pub parent: Option<ObjectId>,
    /// Fractional sort key so a move between two siblings touches one object.
    pub order: f64,
    /// Lucide icon color / accent chosen by the user.
    pub color: Option<String>,
    /// Defaults inherited by everything below this folder.
    pub defaults: Settings,
    /// How this folder's children are ordered.
    #[cfg_attr(feature = "serde", serde(default))]
    pub sort: SortMode,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Connection {
    pub id: ObjectId,
    pub name: String,
    /// `None` = top level.
    pub folder: Option<ObjectId>,
    pub order: f64,
    pub kind: ConnectionKind,
    pub endpoint: Endpoint,
    /// Values set on this connection; anything `None` is inherited.
    pub overrides: Settings,
    pub notes: String,
    pub tags: Vec<String>,
    /// SSH port forwards started with the session.
    pub forwards: Vec<crate::PortForward>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeError {
    NotFound(ObjectId),
    /// Moving a folder into itself or one of its descendants.
    Cycle {
        folder: ObjectId,
        target: ObjectId,
    },
    DuplicateId(ObjectId),
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TreeError::NotFound(id) => write!(f, "object {id} not found"),
            TreeError::Cycle { folder, target } => {
                write!(f, "moving folder {folder} into {target} would create a cycle")
            }
            TreeError::DuplicateId(id) => write!(f, "object {id} already exists"),
        }
    }
}

impl std::error::Error for TreeError {}

/// In-memory connection tree. The store and sync layers persist and replicate
/// it; this type owns the rules (inheritance, cycle checks, paths).
#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub global: Settings,
    /// Keyword-highlight profiles by id.
    pub highlight_profiles: BTreeMap<ObjectId, crate::HighlightProfile>,
    /// Button-bar commands by id.
    pub snippets: BTreeMap<ObjectId, crate::Snippet>,
    /// Named credentials (user name; the password is in the keychain) by id.
    pub credentials: BTreeMap<ObjectId, crate::Credential>,
    /// Synced vault (opt-in): its salt and check value, if set up.
    pub vault: Option<crate::VaultMeta>,
    /// Saved passwords that sync, encrypted, by object id.
    pub secrets: BTreeMap<ObjectId, crate::SyncedSecret>,
    /// How the top level is ordered.
    pub root_sort: SortMode,
    folders: BTreeMap<ObjectId, Folder>,
    connections: BTreeMap<ObjectId, Connection>,
}

impl Tree {
    pub fn new(global: Settings) -> Self {
        Tree {
            global,
            ..Default::default()
        }
    }

    pub fn add_folder(&mut self, folder: Folder) -> Result<(), TreeError> {
        self.check_new_id(&folder.id)?;
        if let Some(p) = &folder.parent {
            self.folder(p)?;
        }
        self.folders.insert(folder.id.clone(), folder);
        Ok(())
    }

    pub fn add_connection(&mut self, conn: Connection) -> Result<(), TreeError> {
        self.check_new_id(&conn.id)?;
        if let Some(f) = &conn.folder {
            self.folder(f)?;
        }
        self.connections.insert(conn.id.clone(), conn);
        Ok(())
    }

    fn check_new_id(&self, id: &ObjectId) -> Result<(), TreeError> {
        if self.folders.contains_key(id) || self.connections.contains_key(id) {
            Err(TreeError::DuplicateId(id.clone()))
        } else {
            Ok(())
        }
    }

    pub fn folder(&self, id: &str) -> Result<&Folder, TreeError> {
        self.folders.get(id).ok_or_else(|| TreeError::NotFound(id.to_string()))
    }

    pub fn connection(&self, id: &str) -> Result<&Connection, TreeError> {
        self.connections
            .get(id)
            .ok_or_else(|| TreeError::NotFound(id.to_string()))
    }

    pub fn folder_mut(&mut self, id: &str) -> Result<&mut Folder, TreeError> {
        self.folders
            .get_mut(id)
            .ok_or_else(|| TreeError::NotFound(id.to_string()))
    }

    pub fn connection_mut(&mut self, id: &str) -> Result<&mut Connection, TreeError> {
        self.connections
            .get_mut(id)
            .ok_or_else(|| TreeError::NotFound(id.to_string()))
    }

    pub fn folders(&self) -> impl Iterator<Item = &Folder> {
        self.folders.values()
    }

    pub fn connections(&self) -> impl Iterator<Item = &Connection> {
        self.connections.values()
    }

    /// How the children of `parent` (`None` = top level) are ordered. A
    /// missing folder counts as name order.
    pub fn sort_mode(&self, parent: Option<&str>) -> SortMode {
        match parent {
            None => self.root_sort,
            Some(id) => self.folders.get(id).map(|f| f.sort).unwrap_or_default(),
        }
    }

    /// Set how the children of `parent` (`None` = top level) are ordered.
    /// Their custom order is kept either way, so switching back to custom
    /// brings the arrangement back.
    pub fn set_sort_mode(&mut self, parent: Option<&str>, mode: SortMode) -> Result<(), TreeError> {
        match parent {
            None => self.root_sort = mode,
            Some(id) => self.folder_mut(id)?.sort = mode,
        }
        Ok(())
    }

    /// Child folders of `parent` (`None` = top level), in display order: by
    /// name, or by `order` then name where the parent is custom-sorted.
    pub fn child_folders(&self, parent: Option<&str>) -> Vec<&Folder> {
        let mut v: Vec<_> = self
            .folders
            .values()
            .filter(|f| f.parent.as_deref() == parent)
            .collect();
        sort_siblings(&mut v, self.sort_mode(parent), |f| (&f.name, f.order, &f.id));
        v
    }

    /// Connections directly in `folder`, in display order (see [`Tree::child_folders`]).
    pub fn child_connections(&self, folder: Option<&str>) -> Vec<&Connection> {
        let mut v: Vec<_> = self
            .connections
            .values()
            .filter(|c| c.folder.as_deref() == folder)
            .collect();
        sort_siblings(&mut v, self.sort_mode(folder), |c| (&c.name, c.order, &c.id));
        v
    }

    /// Folder ids from the top level down to `folder` inclusive.
    pub fn ancestry(&self, folder: &str) -> Result<Vec<ObjectId>, TreeError> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = Some(folder.to_string());
        while let Some(id) = cur {
            if !seen.insert(id.clone()) {
                // Corrupt data (a cycle that slipped in via sync): stop safely.
                break;
            }
            let f = self.folder(&id)?;
            cur = f.parent.clone();
            chain.push(id);
        }
        chain.reverse();
        Ok(chain)
    }

    /// Display path such as `/Datacenter/Spine`.
    pub fn path(&self, folder: Option<&str>) -> Result<String, TreeError> {
        let Some(folder) = folder else { return Ok("/".into()) };
        let names = self
            .ancestry(folder)?
            .iter()
            .map(|id| self.folder(id).map(|f| f.name.clone()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(format!("/{}", names.join("/")))
    }

    /// True if `candidate` is `folder` or lies below it.
    pub fn is_within(&self, candidate: &str, folder: &str) -> bool {
        self.ancestry(candidate)
            .map(|chain| chain.iter().any(|id| id == folder))
            .unwrap_or(false)
    }

    /// Move a folder under `new_parent`, rejecting moves that create a cycle.
    pub fn move_folder(&mut self, id: &str, new_parent: Option<&str>) -> Result<(), TreeError> {
        self.folder(id)?;
        if let Some(target) = new_parent {
            self.folder(target)?;
            if self.is_within(target, id) {
                return Err(TreeError::Cycle {
                    folder: id.into(),
                    target: target.into(),
                });
            }
        }
        self.folder_mut(id)?.parent = new_parent.map(str::to_string);
        Ok(())
    }

    pub fn move_connection(&mut self, id: &str, folder: Option<&str>) -> Result<(), TreeError> {
        if let Some(f) = folder {
            self.folder(f)?;
        }
        self.connection_mut(id)?.folder = folder.map(str::to_string);
        Ok(())
    }

    /// Remove a folder and everything below it. Returns removed ids
    /// (folders and connections) so the sync layer can tombstone them.
    pub fn remove_folder(&mut self, id: &str) -> Result<Vec<ObjectId>, TreeError> {
        self.folder(id)?;
        let doomed_folders: Vec<ObjectId> = self.folders.keys().filter(|f| self.is_within(f, id)).cloned().collect();
        let doomed_conns: Vec<ObjectId> = self
            .connections
            .values()
            .filter(|c| {
                c.folder
                    .as_deref()
                    .is_some_and(|f| doomed_folders.iter().any(|d| d == f))
            })
            .map(|c| c.id.clone())
            .collect();
        for c in &doomed_conns {
            self.connections.remove(c);
        }
        for f in &doomed_folders {
            self.folders.remove(f);
        }
        Ok(doomed_conns.into_iter().chain(doomed_folders).collect())
    }

    pub fn remove_connection(&mut self, id: &str) -> Result<Connection, TreeError> {
        self.connections
            .remove(id)
            .ok_or_else(|| TreeError::NotFound(id.to_string()))
    }

    /// Effective settings for a connection: own overrides, then the nearest
    /// folder upward, then global defaults.
    pub fn resolve(&self, connection: &str) -> Result<Resolved, TreeError> {
        let conn = self.connection(connection)?;
        let mut out = Resolved::default();
        out.settings.fill_from(&conn.overrides, &Source::Own, &mut out.sources);
        self.fill_inherited(conn.folder.as_deref(), &mut out)?;
        Ok(out)
    }

    /// Effective settings for a folder itself: its own defaults, then the
    /// nearest folder upward, then global defaults.
    pub fn resolve_folder(&self, folder: &str) -> Result<Resolved, TreeError> {
        self.folder(folder)?;
        let mut out = Resolved::default();
        self.fill_inherited(Some(folder), &mut out)?;
        Ok(out)
    }

    /// Fill what's still unset from `folder` and those above it, then global.
    fn fill_inherited(&self, folder: Option<&str>, out: &mut Resolved) -> Result<(), TreeError> {
        if let Some(folder) = folder {
            for fid in self.ancestry(folder)?.iter().rev() {
                let f = self.folder(fid)?;
                out.settings
                    .fill_from(&f.defaults, &Source::Folder(fid.clone()), &mut out.sources);
            }
        }
        out.settings.fill_from(&self.global, &Source::Global, &mut out.sources);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SerialSettings, NO_TAB_COLOR};

    fn folder(id: &str, parent: Option<&str>, defaults: Settings) -> Folder {
        Folder {
            id: id.into(),
            name: id.to_uppercase(),
            parent: parent.map(Into::into),
            order: 0.0,
            color: None,
            defaults,
            sort: SortMode::Name,
        }
    }

    fn conn(id: &str, folder: Option<&str>, overrides: Settings) -> Connection {
        Connection {
            id: id.into(),
            name: id.into(),
            folder: folder.map(Into::into),
            order: 0.0,
            kind: ConnectionKind::Ssh,
            endpoint: Endpoint::network(ConnectionKind::Ssh, format!("{id}.lab")),
            overrides,
            notes: String::new(),
            tags: vec![],
            forwards: vec![],
        }
    }

    fn sample() -> Tree {
        let mut t = Tree::new(Settings {
            username: Some("global-user".into()),
            keepalive_secs: Some(30),
            log_enabled: Some(false),
            ..Default::default()
        });
        t.add_folder(folder(
            "dc",
            None,
            Settings {
                username: Some("netadmin".into()),
                log_enabled: Some(true),
                ..Default::default()
            },
        ))
        .unwrap();
        t.add_folder(folder(
            "spine",
            Some("dc"),
            Settings {
                jump_host: Some("bastion".into()),
                tab_color: Some("#d64545".into()),
                ..Default::default()
            },
        ))
        .unwrap();
        t.add_connection(conn(
            "spine01",
            Some("spine"),
            Settings {
                tab_color: Some("#3366ff".into()),
                ..Default::default()
            },
        ))
        .unwrap();
        t
    }

    #[test]
    fn resolve_walks_up_the_tree() {
        let t = sample();
        let r = t.resolve("spine01").unwrap();
        assert_eq!(r.settings.tab_color.as_deref(), Some("#3366ff"));
        assert_eq!(r.source_of("tab_color"), Some(&Source::Own));
        assert_eq!(r.settings.jump_host.as_deref(), Some("bastion"));
        assert_eq!(r.source_of("jump_host"), Some(&Source::Folder("spine".into())));
        // nearest folder wins over global
        assert_eq!(r.settings.username.as_deref(), Some("netadmin"));
        assert_eq!(r.source_of("username"), Some(&Source::Folder("dc".into())));
        assert_eq!(r.settings.log_enabled, Some(true));
        assert_eq!(r.settings.keepalive_secs, Some(30));
        assert_eq!(r.source_of("keepalive_secs"), Some(&Source::Global));
        assert_eq!(r.source_of("credential_id"), None);
    }

    #[test]
    fn folders_resolve_their_own_color_then_upward() {
        let mut t = sample();
        t.add_folder(folder("leaf", Some("spine"), Settings::default()))
            .unwrap();
        let color = |id: &str| {
            let r = t.resolve_folder(id).unwrap();
            r.settings.shown_tab_color().map(str::to_string)
        };
        assert_eq!(color("dc"), None);
        assert_eq!(color("spine").as_deref(), Some("#d64545"));
        assert_eq!(color("leaf").as_deref(), Some("#d64545"));
        assert_eq!(
            t.resolve_folder("leaf").unwrap().source_of("tab_color"),
            Some(&Source::Folder("spine".into()))
        );
        assert!(t.resolve_folder("nope").is_err());
    }

    #[test]
    fn no_color_overrides_a_parent_color() {
        let mut t = sample();
        let none = Settings {
            tab_color: Some(NO_TAB_COLOR.into()),
            ..Default::default()
        };
        t.add_folder(folder("quiet", Some("spine"), none.clone())).unwrap();
        t.add_folder(folder("below", Some("quiet"), Settings::default()))
            .unwrap();
        t.add_connection(conn("c1", Some("below"), Settings::default()))
            .unwrap();
        t.add_connection(conn("c2", Some("spine"), none)).unwrap();
        for id in ["c1", "c2"] {
            assert_eq!(t.resolve(id).unwrap().settings.shown_tab_color(), None, "{id}");
        }
        assert_eq!(t.resolve_folder("below").unwrap().settings.shown_tab_color(), None);
        // a color set below "no color" shows again
        t.connection_mut("c1").unwrap().overrides.tab_color = Some("#3366ff".into());
        assert_eq!(t.resolve("c1").unwrap().settings.shown_tab_color(), Some("#3366ff"));
    }

    #[test]
    fn paths_and_children() {
        let mut t = sample();
        assert_eq!(t.path(Some("spine")).unwrap(), "/DC/SPINE");
        assert_eq!(t.path(None).unwrap(), "/");
        t.add_folder(folder("leaf", Some("dc"), Settings::default())).unwrap();
        let kids: Vec<_> = t.child_folders(Some("dc")).iter().map(|f| f.id.clone()).collect();
        assert_eq!(kids, vec!["leaf", "spine"]);
        assert_eq!(t.child_connections(Some("spine")).len(), 1);
    }

    #[test]
    fn name_sort_ignores_order_and_case() {
        let mut t = Tree::default();
        for (i, name) in ["delta", "Alpha", "charlie", "Bravo"].iter().enumerate() {
            let mut c = conn(name, None, Settings::default());
            // Arranged backwards, to show name order ignores it.
            c.order = -(i as f64);
            t.add_connection(c).unwrap();
        }
        let names = |t: &Tree| -> Vec<String> { t.child_connections(None).iter().map(|c| c.name.clone()).collect() };
        assert_eq!(t.sort_mode(None), SortMode::Name);
        assert_eq!(names(&t), ["Alpha", "Bravo", "charlie", "delta"]);
        t.set_sort_mode(None, SortMode::Custom).unwrap();
        assert_eq!(names(&t), ["Bravo", "charlie", "Alpha", "delta"]);
        // Switching back and forth keeps the custom arrangement.
        t.set_sort_mode(None, SortMode::Name).unwrap();
        t.set_sort_mode(None, SortMode::Custom).unwrap();
        assert_eq!(names(&t), ["Bravo", "charlie", "Alpha", "delta"]);
    }

    #[test]
    fn each_folder_has_its_own_sort_mode() {
        let mut t = sample();
        for (id, order) in [("b", 0.0), ("a", 1.0)] {
            let mut f = folder(id, Some("dc"), Settings::default());
            f.order = order;
            t.add_folder(f).unwrap();
        }
        let kids = |t: &Tree| -> Vec<String> { t.child_folders(Some("dc")).iter().map(|f| f.id.clone()).collect() };
        assert_eq!(kids(&t), ["a", "b", "spine"]);
        t.set_sort_mode(Some("dc"), SortMode::Custom).unwrap();
        assert_eq!(t.sort_mode(Some("dc")), SortMode::Custom);
        assert_eq!(t.sort_mode(Some("spine")), SortMode::Name);
        assert_eq!(t.sort_mode(None), SortMode::Name);
        // Ties on `order` fall back to the name.
        assert_eq!(kids(&t), ["b", "spine", "a"]);
        assert!(t.set_sort_mode(Some("nope"), SortMode::Custom).is_err());
    }

    #[test]
    fn name_order_counts_numbers_as_numbers() {
        let mut names = vec!["sw10", "SW2", "sw1", "router", "sw02b", "Sw2", "sw"];
        names.sort_by(|a, b| by_name(a, b));
        assert_eq!(names, ["router", "sw", "sw1", "SW2", "Sw2", "sw02b", "sw10"]);
    }

    #[test]
    fn sort_mode_round_trips_and_tolerates_unknown_values() {
        assert_eq!(SortMode::parse(SortMode::Custom.as_str()), SortMode::Custom);
        assert_eq!(SortMode::parse(SortMode::Name.as_str()), SortMode::Name);
        assert_eq!(SortMode::parse("by-date"), SortMode::Name);
    }

    #[test]
    fn move_rejects_cycles() {
        let mut t = sample();
        assert_eq!(
            t.move_folder("dc", Some("spine")),
            Err(TreeError::Cycle {
                folder: "dc".into(),
                target: "spine".into()
            })
        );
        assert!(t.move_folder("dc", Some("dc")).is_err());
        t.move_folder("spine", None).unwrap();
        assert_eq!(t.path(Some("spine")).unwrap(), "/SPINE");
        // after the move spine01 no longer inherits from dc
        assert_eq!(
            t.resolve("spine01").unwrap().settings.username.as_deref(),
            Some("global-user")
        );
    }

    #[test]
    fn remove_folder_cascades() {
        let mut t = sample();
        let mut serial = conn("con1", Some("dc"), Settings::default());
        serial.kind = ConnectionKind::Serial;
        serial.endpoint = Endpoint::Serial(SerialSettings::console("COM3"));
        t.add_connection(serial).unwrap();
        let mut removed = t.remove_folder("dc").unwrap();
        removed.sort();
        assert_eq!(removed, vec!["con1", "dc", "spine", "spine01"]);
        assert_eq!(t.folders().count(), 0);
        assert_eq!(t.connections().count(), 0);
    }

    #[test]
    fn rejects_duplicates_and_missing_parents() {
        let mut t = sample();
        assert_eq!(
            t.add_folder(folder("dc", None, Settings::default())),
            Err(TreeError::DuplicateId("dc".into()))
        );
        assert!(t.add_connection(conn("x", Some("nope"), Settings::default())).is_err());
    }
}

//! The windows the shell has created.
//!
//! A window exists for the application exactly as long as it is in this registry. Its entry gives
//! it an owner id (a number that is never used again in this run) and a label (the name Tauri
//! knows the window by, which is how a request is traced back to its window). A window that is
//! not here cannot make a request and receives no event.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use git_workbench_core::ipc::{Caller, InspectorKind, OwnerId, WindowKind};
use git_workbench_core::{Error, Result};
use serde_json::Value;

/// A main window may have this many inspector windows, counting those that are still opening.
pub const MAX_INSPECTORS_PER_WINDOW: usize = 8;

/// What a window is for.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowRole {
    /// A repository window. It shows one workspace for its whole life.
    Main { workspace_id: String },
    /// A read-only inspector opened from the window `parent`, with the context it starts from.
    Inspector {
        kind: InspectorKind,
        parent: OwnerId,
        context: Value,
    },
}

/// Something to do once a window's document has loaded for the first time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadAction {
    /// Bring the window to the front: it was opened or chosen by a workspace switch.
    Focus,
    /// Close this other window: the one a workspace switch replaces.
    Close(OwnerId),
}

/// Where a window is on the way to showing its document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadState {
    /// Not loaded yet: the action was queued.
    Waiting,
    Loaded,
    /// The window is not registered any more.
    Gone,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowEntry {
    pub owner_id: OwnerId,
    pub label: String,
    pub role: WindowRole,
}

impl WindowEntry {
    pub fn kind(&self) -> WindowKind {
        match &self.role {
            WindowRole::Main { .. } => WindowKind::Main,
            WindowRole::Inspector { kind, .. } => WindowKind::Inspector(*kind),
        }
    }

    pub fn caller(&self) -> Caller {
        Caller {
            owner_id: self.owner_id,
            kind: self.kind(),
        }
    }
}

struct Slot {
    entry: WindowEntry,
    loaded: bool,
    /// Whether the document the window shows is the application's. Events go nowhere else.
    application_document: bool,
    after_load: Vec<LoadAction>,
}

#[derive(Default)]
struct Inner {
    /// The owner id given out last. Ids start at 1 and only grow.
    last_owner_id: OwnerId,
    /// Ordered by owner id, which is the order of creation.
    windows: BTreeMap<OwnerId, Slot>,
    labels: HashMap<String, OwnerId>,
    /// Inspectors a window has asked for that are not registered yet.
    opening_inspectors: HashMap<OwnerId, usize>,
    /// The main window that launch paths, a second launch and activation go to.
    current_main: Option<OwnerId>,
}

impl Inner {
    fn allocate(&mut self, prefix: &str, role: WindowRole) -> Result<WindowEntry> {
        let owner_id = self
            .last_owner_id
            .checked_add(1)
            .ok_or_else(|| Error::internal("No window identifier is left in this run."))?;
        self.last_owner_id = owner_id;
        let entry = WindowEntry {
            owner_id,
            label: format!("{prefix}-{owner_id}"),
            role,
        };
        self.labels.insert(entry.label.clone(), owner_id);
        self.windows.insert(
            owner_id,
            Slot {
                entry: entry.clone(),
                loaded: false,
                // A window is created on the application document and is not let off it.
                application_document: true,
                after_load: Vec::new(),
            },
        );
        Ok(entry)
    }

    fn inspectors_of(&self, parent: OwnerId) -> impl Iterator<Item = &WindowEntry> {
        self.windows
            .values()
            .map(|slot| &slot.entry)
            .filter(move |entry| matches!(entry.role, WindowRole::Inspector { parent: owner, .. } if owner == parent))
    }

    fn release_opening(&mut self, parent: OwnerId) {
        if let Some(count) = self.opening_inspectors.get_mut(&parent) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.opening_inspectors.remove(&parent);
            }
        }
    }
}

/// What [`WindowRegistry::remove`] took out.
#[derive(Debug, Clone, PartialEq)]
pub struct RemovedWindow {
    pub entry: WindowEntry,
    /// The inspectors that were opened from the removed window and are still registered.
    pub inspectors: Vec<WindowEntry>,
}

#[derive(Default)]
pub struct WindowRegistry {
    inner: Mutex<Inner>,
}

impl WindowRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers a main window for `workspace_id` and makes it the current one. Its label is
    /// `main-<owner id>`.
    pub fn add_main(&self, workspace_id: &str) -> Result<WindowEntry> {
        let mut inner = self.lock();
        let entry = inner.allocate(
            "main",
            WindowRole::Main {
                workspace_id: workspace_id.to_owned(),
            },
        )?;
        inner.current_main = Some(entry.owner_id);
        Ok(entry)
    }

    /// Reserves one of `parent`'s inspector places while the request is checked. The place is
    /// given back when the returned value is dropped, or kept by [`OpeningInspector::register`].
    ///
    /// `limit_message` is what the user is told when the window already has
    /// [`MAX_INSPECTORS_PER_WINDOW`] inspectors open or opening.
    pub fn begin_inspector(self: &Arc<Self>, parent: OwnerId, limit_message: &str) -> Result<OpeningInspector> {
        let mut inner = self.lock();
        let opening = inner.opening_inspectors.get(&parent).copied().unwrap_or(0);
        if opening + inner.inspectors_of(parent).count() >= MAX_INSPECTORS_PER_WINDOW {
            return Err(Error::operation_failed(limit_message));
        }
        inner.opening_inspectors.insert(parent, opening + 1);
        Ok(OpeningInspector {
            registry: Arc::clone(self),
            parent,
            reserved: true,
        })
    }

    /// Takes a window out. From this moment it can make no request and receives no event.
    /// Returns `None` when it was already removed, so cleanup runs once however it is reached.
    pub fn remove(&self, owner_id: OwnerId) -> Option<RemovedWindow> {
        let mut inner = self.lock();
        let slot = inner.windows.remove(&owner_id)?;
        inner.labels.remove(&slot.entry.label);
        inner.opening_inspectors.remove(&owner_id);
        if inner.current_main == Some(owner_id) {
            // The main window created last takes over.
            inner.current_main = inner
                .windows
                .values()
                .rev()
                .find(|other| matches!(other.entry.role, WindowRole::Main { .. }))
                .map(|other| other.entry.owner_id);
        }
        let inspectors = inner.inspectors_of(owner_id).cloned().collect();
        Some(RemovedWindow {
            entry: slot.entry,
            inspectors,
        })
    }

    pub fn contains(&self, owner_id: OwnerId) -> bool {
        self.lock().windows.contains_key(&owner_id)
    }

    pub fn entry(&self, owner_id: OwnerId) -> Option<WindowEntry> {
        self.lock().windows.get(&owner_id).map(|slot| slot.entry.clone())
    }

    pub fn label_of(&self, owner_id: OwnerId) -> Option<String> {
        self.lock().windows.get(&owner_id).map(|slot| slot.entry.label.clone())
    }

    /// The window a label belongs to, as the caller of its requests.
    pub fn caller_for_label(&self, label: &str) -> Option<Caller> {
        let inner = self.lock();
        let owner_id = inner.labels.get(label)?;
        inner.windows.get(owner_id).map(|slot| slot.entry.caller())
    }

    /// Every registered window, oldest first.
    pub fn entries(&self) -> Vec<WindowEntry> {
        self.lock().windows.values().map(|slot| slot.entry.clone()).collect()
    }

    /// The open main windows, oldest first.
    pub fn main_windows(&self) -> Vec<OwnerId> {
        self.lock()
            .windows
            .values()
            .filter(|slot| matches!(slot.entry.role, WindowRole::Main { .. }))
            .map(|slot| slot.entry.owner_id)
            .collect()
    }

    /// The workspace a main window shows.
    pub fn workspace_of(&self, owner_id: OwnerId) -> Option<String> {
        match &self.lock().windows.get(&owner_id)?.entry.role {
            WindowRole::Main { workspace_id } => Some(workspace_id.clone()),
            WindowRole::Inspector { .. } => None,
        }
    }

    /// The main window that shows `workspace_id`, if one is open.
    pub fn workspace_owner(&self, workspace_id: &str) -> Option<OwnerId> {
        self.lock()
            .windows
            .values()
            .find(|slot| matches!(&slot.entry.role, WindowRole::Main { workspace_id: id } if id == workspace_id))
            .map(|slot| slot.entry.owner_id)
    }

    pub fn current_main(&self) -> Option<OwnerId> {
        self.lock().current_main
    }

    /// Makes a main window the current one. Anything else is ignored.
    pub fn set_current_main(&self, owner_id: OwnerId) {
        let mut inner = self.lock();
        if matches!(
            inner.windows.get(&owner_id).map(|slot| &slot.entry.role),
            Some(WindowRole::Main { .. })
        ) {
            inner.current_main = Some(owner_id);
        }
    }

    /// Records which kind of document the window started or finished loading.
    pub fn set_application_document(&self, owner_id: OwnerId, application_document: bool) {
        if let Some(slot) = self.lock().windows.get_mut(&owner_id) {
            slot.application_document = application_document;
        }
    }

    /// The label to address an event to: the window is registered and shows the application.
    pub fn event_target(&self, owner_id: OwnerId) -> Option<String> {
        self.lock()
            .windows
            .get(&owner_id)
            .filter(|slot| slot.application_document)
            .map(|slot| slot.entry.label.clone())
    }

    pub fn is_loaded(&self, owner_id: OwnerId) -> bool {
        self.lock().windows.get(&owner_id).is_some_and(|slot| slot.loaded)
    }

    /// Records that the window's document has loaded. The first time, this returns what was
    /// waiting for it; later loads (a reload) and unknown windows return `None`.
    pub fn mark_loaded(&self, owner_id: OwnerId) -> Option<Vec<LoadAction>> {
        let mut inner = self.lock();
        let slot = inner.windows.get_mut(&owner_id)?;
        if slot.loaded {
            return None;
        }
        slot.loaded = true;
        Some(std::mem::take(&mut slot.after_load))
    }

    /// Runs `action` once the window has loaded for the first time. When it has loaded already
    /// nothing is queued and the caller acts itself.
    pub fn after_load(&self, owner_id: OwnerId, action: LoadAction) -> LoadState {
        let mut inner = self.lock();
        match inner.windows.get_mut(&owner_id) {
            Some(slot) if slot.loaded => LoadState::Loaded,
            Some(slot) => {
                slot.after_load.push(action);
                LoadState::Waiting
            }
            None => LoadState::Gone,
        }
    }

    /// The context an inspector of `kind` was opened with. `None` for any other window.
    pub fn inspector_context(&self, owner_id: OwnerId, kind: InspectorKind) -> Option<Value> {
        match &self.lock().windows.get(&owner_id)?.entry.role {
            WindowRole::Inspector {
                kind: actual, context, ..
            } if *actual == kind => Some(context.clone()),
            _ => None,
        }
    }
}

/// One reserved inspector place of a window.
pub struct OpeningInspector {
    registry: Arc<WindowRegistry>,
    parent: OwnerId,
    reserved: bool,
}

impl OpeningInspector {
    /// Turns the reservation into a registered inspector window labelled `inspector-<owner id>`.
    /// Fails when the window that asked for it has closed in the meantime.
    pub fn register(mut self, kind: InspectorKind, context: Value) -> Result<WindowEntry> {
        let mut inner = self.registry.lock();
        self.reserved = false;
        inner.release_opening(self.parent);
        if !inner.windows.contains_key(&self.parent) {
            return Err(Error::unavailable("The source window was closed."));
        }
        inner.allocate(
            "inspector",
            WindowRole::Inspector {
                kind,
                parent: self.parent,
                context,
            },
        )
    }
}

impl Drop for OpeningInspector {
    fn drop(&mut self) {
        if self.reserved {
            self.registry.lock().release_opening(self.parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use git_workbench_core::ErrorCode;
    use serde_json::json;

    use super::*;

    const LIMIT: &str = "Close an inspection window before opening another one.";

    fn registry() -> Arc<WindowRegistry> {
        Arc::new(WindowRegistry::new())
    }

    fn inspector(registry: &Arc<WindowRegistry>, parent: OwnerId, kind: InspectorKind) -> WindowEntry {
        registry
            .begin_inspector(parent, LIMIT)
            .unwrap()
            .register(kind, json!({ "kind": format!("{kind:?}") }))
            .unwrap()
    }

    #[test]
    fn owner_ids_and_labels_are_allocated_in_order_and_never_reused() {
        let registry = registry();
        let first = registry.add_main("default").unwrap();
        assert_eq!((first.owner_id, first.label.as_str()), (1, "main-1"));
        let child = inspector(&registry, first.owner_id, InspectorKind::Blame);
        assert_eq!((child.owner_id, child.label.as_str()), (2, "inspector-2"));

        assert!(registry.remove(child.owner_id).is_some());
        assert!(registry.remove(first.owner_id).is_some());
        assert!(registry.entries().is_empty());

        // A new window never takes the number or the label of a closed one.
        let second = registry.add_main("default").unwrap();
        assert_eq!((second.owner_id, second.label.as_str()), (3, "main-3"));
        assert_eq!(registry.caller_for_label("main-1"), None);
        assert_eq!(registry.caller_for_label("inspector-2"), None);
        assert_eq!(registry.caller_for_label("main-3"), Some(Caller::main(3)));
    }

    #[test]
    fn a_label_resolves_to_its_window_and_its_kind() {
        let registry = registry();
        let main = registry.add_main("default").unwrap();
        let details = inspector(&registry, main.owner_id, InspectorKind::CommitDetails);
        assert_eq!(
            registry.caller_for_label(&main.label),
            Some(Caller::main(main.owner_id))
        );
        assert_eq!(
            registry.caller_for_label(&details.label),
            Some(Caller {
                owner_id: details.owner_id,
                kind: WindowKind::Inspector(InspectorKind::CommitDetails)
            })
        );
        for unknown in [
            "",
            "main",
            "main-",
            "main-2",
            "main-01",
            "MAIN-1",
            "inspector-1",
            "main-1 ",
        ] {
            assert_eq!(registry.caller_for_label(unknown), None, "{unknown:?}");
        }
    }

    #[test]
    fn a_window_is_removed_once_and_reports_its_inspectors() {
        let registry = registry();
        let main = registry.add_main("default").unwrap();
        let other = registry.add_main("123e4567-e89b-12d3-a456-426614174000").unwrap();
        let first = inspector(&registry, main.owner_id, InspectorKind::FileHistory);
        let second = inspector(&registry, main.owner_id, InspectorKind::Blame);
        let unrelated = inspector(&registry, other.owner_id, InspectorKind::Blame);

        let removed = registry.remove(main.owner_id).unwrap();
        assert_eq!(removed.entry, main);
        assert_eq!(removed.inspectors, [first.clone(), second.clone()]);
        assert_eq!(registry.remove(main.owner_id), None);
        assert!(!registry.contains(main.owner_id));
        // The inspectors stay registered until their own windows close.
        assert!(registry.contains(first.owner_id) && registry.contains(unrelated.owner_id));
        assert!(registry.remove(first.owner_id).unwrap().inspectors.is_empty());
    }

    #[test]
    fn a_window_keeps_one_workspace_and_a_workspace_has_one_window() {
        let registry = registry();
        let work = registry.add_main("default").unwrap();
        let home = registry.add_main("123e4567-e89b-12d3-a456-426614174000").unwrap();
        let child = inspector(&registry, work.owner_id, InspectorKind::Blame);
        assert_eq!(registry.workspace_of(work.owner_id).as_deref(), Some("default"));
        assert_eq!(registry.workspace_of(child.owner_id), None);
        assert_eq!(registry.workspace_owner("default"), Some(work.owner_id));
        assert_eq!(
            registry.workspace_owner("123e4567-e89b-12d3-a456-426614174000"),
            Some(home.owner_id)
        );
        assert_eq!(registry.workspace_owner("missing"), None);
        assert_eq!(registry.main_windows(), [work.owner_id, home.owner_id]);
        registry.remove(work.owner_id);
        assert_eq!(registry.workspace_owner("default"), None);
        assert_eq!(registry.main_windows(), [home.owner_id]);
    }

    #[test]
    fn the_current_main_window_follows_creation_focus_and_closing() {
        let registry = registry();
        assert_eq!(registry.current_main(), None);
        let first = registry.add_main("default").unwrap();
        let second = registry.add_main("123e4567-e89b-12d3-a456-426614174000").unwrap();
        let third = registry.add_main("123e4567-e89b-12d3-a456-426614174001").unwrap();
        assert_eq!(registry.current_main(), Some(third.owner_id));
        registry.set_current_main(first.owner_id);
        assert_eq!(registry.current_main(), Some(first.owner_id));
        // An inspector or an unknown window never becomes the current main window.
        let child = inspector(&registry, first.owner_id, InspectorKind::Blame);
        registry.set_current_main(child.owner_id);
        registry.set_current_main(99);
        assert_eq!(registry.current_main(), Some(first.owner_id));
        // Closing another window changes nothing; closing the current one hands over to the
        // main window created last.
        registry.remove(second.owner_id);
        assert_eq!(registry.current_main(), Some(first.owner_id));
        registry.remove(first.owner_id);
        assert_eq!(registry.current_main(), Some(third.owner_id));
        registry.remove(third.owner_id);
        assert_eq!(registry.current_main(), None);
    }

    #[test]
    fn at_most_eight_inspectors_are_open_or_opening_per_window() {
        let registry = registry();
        let main = registry.add_main("default").unwrap();
        let other = registry.add_main("123e4567-e89b-12d3-a456-426614174000").unwrap();
        let mut open: Vec<WindowEntry> = (0..5)
            .map(|_| inspector(&registry, main.owner_id, InspectorKind::Blame))
            .collect();
        let opening: Vec<OpeningInspector> = (0..3)
            .map(|_| registry.begin_inspector(main.owner_id, LIMIT).unwrap())
            .collect();

        let refused = registry.begin_inspector(main.owner_id, LIMIT).err().unwrap();
        let expected = refused.as_expected().unwrap();
        assert_eq!(
            (expected.code, expected.message.as_str()),
            (ErrorCode::OperationFailed, LIMIT)
        );
        // The limit is per window.
        drop(registry.begin_inspector(other.owner_id, LIMIT).unwrap());

        // A request that fails gives its place back.
        drop(opening);
        let again = registry.begin_inspector(main.owner_id, LIMIT).unwrap();
        // Registering keeps the place: it becomes an open inspector, counted once.
        open.push(again.register(InspectorKind::FileHistory, Value::Null).unwrap());
        open.push(inspector(&registry, main.owner_id, InspectorKind::Blame));
        open.push(inspector(&registry, main.owner_id, InspectorKind::Blame));
        assert_eq!(open.len(), 8);
        assert!(registry.begin_inspector(main.owner_id, LIMIT).is_err());
        // Closing one makes room for one.
        registry.remove(open[0].owner_id);
        assert!(registry.begin_inspector(main.owner_id, LIMIT).is_ok());
    }

    #[test]
    fn an_inspector_cannot_be_registered_for_a_window_that_closed() {
        let registry = registry();
        let main = registry.add_main("default").unwrap();
        let opening = registry.begin_inspector(main.owner_id, LIMIT).unwrap();
        registry.remove(main.owner_id);
        let error = opening.register(InspectorKind::Blame, Value::Null).unwrap_err();
        let expected = error.as_expected().unwrap();
        assert_eq!(
            (expected.code, expected.message.as_str()),
            (ErrorCode::Unavailable, "The source window was closed.")
        );
        assert!(registry.entries().is_empty());
    }

    #[test]
    fn an_inspector_returns_its_own_context_only() {
        let registry = registry();
        let main = registry.add_main("default").unwrap();
        let blame = registry
            .begin_inspector(main.owner_id, LIMIT)
            .unwrap()
            .register(InspectorKind::Blame, json!({ "path": "src/lib.rs" }))
            .unwrap();
        assert_eq!(
            registry.inspector_context(blame.owner_id, InspectorKind::Blame),
            Some(json!({ "path": "src/lib.rs" }))
        );
        assert_eq!(
            registry.inspector_context(blame.owner_id, InspectorKind::FileHistory),
            None
        );
        assert_eq!(registry.inspector_context(main.owner_id, InspectorKind::Blame), None);
        assert_eq!(registry.inspector_context(99, InspectorKind::Blame), None);
    }

    #[test]
    fn events_are_addressed_only_to_a_registered_window_on_the_application_document() {
        let registry = registry();
        let main = registry.add_main("default").unwrap();
        assert_eq!(registry.event_target(main.owner_id).as_deref(), Some("main-1"));
        // Anything else that got loaded receives nothing, until the application is back.
        registry.set_application_document(main.owner_id, false);
        assert_eq!(registry.event_target(main.owner_id), None);
        registry.set_application_document(main.owner_id, true);
        assert_eq!(registry.event_target(main.owner_id).as_deref(), Some("main-1"));
        registry.remove(main.owner_id);
        assert_eq!(registry.event_target(main.owner_id), None);
        // Unknown windows are ignored.
        registry.set_application_document(99, true);
        assert_eq!(registry.event_target(99), None);
    }

    #[test]
    fn work_waits_for_the_first_load_only() {
        let registry = registry();
        let main = registry.add_main("default").unwrap();
        assert!(!registry.is_loaded(main.owner_id));
        assert_eq!(
            registry.after_load(main.owner_id, LoadAction::Focus),
            LoadState::Waiting
        );
        assert_eq!(
            registry.after_load(main.owner_id, LoadAction::Close(7)),
            LoadState::Waiting
        );
        assert_eq!(
            registry.mark_loaded(main.owner_id),
            Some(vec![LoadAction::Focus, LoadAction::Close(7)])
        );
        assert!(registry.is_loaded(main.owner_id));
        // A reload reports nothing, and nothing can wait for a loaded or missing window.
        assert_eq!(registry.mark_loaded(main.owner_id), None);
        assert_eq!(registry.after_load(main.owner_id, LoadAction::Focus), LoadState::Loaded);
        assert_eq!(registry.after_load(99, LoadAction::Focus), LoadState::Gone);
        assert_eq!(registry.mark_loaded(99), None);
    }
}

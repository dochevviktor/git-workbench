//! What stands in for the desktop in a test build: scripted answers for native dialogs, and a
//! record of everything the application asked the desktop to do.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use git_workbench_core::ipc::OwnerId;
use git_workbench_core::shell::{FileFilter, OpenDialog, SaveDialog};
use git_workbench_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app::lock;
use crate::shell::{Message, MessageButtons};

/// No test asks more than a handful of dialogs; a runaway loop must not fill the memory.
const MAX_RECORDS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DialogKind {
    Open,
    Save,
    Message,
}

/// What a scripted dialog answers. One member: `{ "paths": [...] }` for a picker,
/// `{ "path": "..." | null }` for a save dialog, `{ "confirm": true | false }` for a message box,
/// `{ "error": "..." }` to make the dialog itself fail.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum DialogAnswer {
    Paths(Vec<PathBuf>),
    Path(Option<PathBuf>),
    Confirm(bool),
    Error(String),
}

impl DialogAnswer {
    fn fits(&self, kind: DialogKind) -> bool {
        matches!(
            (self, kind),
            (Self::Paths(_), DialogKind::Open)
                | (Self::Path(_), DialogKind::Save)
                | (Self::Confirm(_), DialogKind::Message)
                | (Self::Error(_), DialogKind::Open | DialogKind::Save)
        )
    }
}

/// One line of the script: which dialogs it answers and with what. The first rule that matches a
/// dialog answers it; a rule marked `once` is used up by that.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DialogRule {
    pub kind: DialogKind,
    /// Matches when the dialog's title contains this text.
    #[serde(default)]
    pub title_includes: Option<String>,
    /// Matches when a message box's message or detail contains this text.
    #[serde(default)]
    pub message_includes: Option<String>,
    #[serde(default)]
    pub once: bool,
    pub answer: DialogAnswer,
}

impl DialogRule {
    pub fn check(&self) -> std::result::Result<(), String> {
        if !self.answer.fits(self.kind) {
            return Err(format!("this answer does not fit a dialog of kind {:?}", self.kind));
        }
        if self.message_includes.is_some() && self.kind != DialogKind::Message {
            return Err("only a message box has a message to match".to_owned());
        }
        Ok(())
    }

    fn matches(&self, kind: DialogKind, title: &str, message: &str) -> bool {
        self.kind == kind
            && self.title_includes.as_deref().is_none_or(|text| title.contains(text))
            && self
                .message_includes
                .as_deref()
                .is_none_or(|text| message.contains(text))
    }
}

/// A dialog the application asked for.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Asked {
    /// Counts dialogs from 1 in the order they were asked.
    pub sequence: u64,
    pub kind: DialogKind,
    pub owner_id: OwnerId,
    pub title: String,
    /// Everything else the dialog was asked with.
    pub request: Value,
    /// Whether a rule of the script answered. Without one a picker is cancelled and a message
    /// box is declined.
    pub scripted: bool,
    pub answer: Value,
}

/// Something the application handed to the system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Opened {
    pub sequence: u64,
    /// `external` for a link, `path` for a folder shown in the file manager.
    pub kind: &'static str,
    pub target: String,
    /// What the application was told: `false` when the test scripted a failure, or when the
    /// folder does not exist.
    pub opened: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardAccess {
    Read,
    Write,
}

/// Which requests to the desktop fail until the test says otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Failures {
    #[serde(default)]
    pub open_external: bool,
    #[serde(default)]
    pub open_path: bool,
    #[serde(default)]
    pub clipboard_read: bool,
    #[serde(default)]
    pub clipboard_write: bool,
}

#[derive(Default)]
struct State {
    rules: Vec<DialogRule>,
    asked: Vec<Asked>,
    opened: Vec<Opened>,
    sequence: u64,
    failures: Failures,
    clipboard_reads: u64,
    clipboard_writes: u64,
}

impl State {
    fn next(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    /// The answer of the first rule that matches, used up if it applies once.
    fn answer(&mut self, kind: DialogKind, title: &str, message: &str) -> Option<DialogAnswer> {
        let index = self.rules.iter().position(|rule| rule.matches(kind, title, message))?;
        if self.rules[index].once {
            Some(self.rules.remove(index).answer)
        } else {
            Some(self.rules[index].answer.clone())
        }
    }

    fn record(&mut self, asked: Asked) {
        if self.asked.len() < MAX_RECORDS {
            self.asked.push(asked);
        }
    }
}

#[derive(Default)]
pub struct Doubles {
    state: Mutex<State>,
}

fn filters(filters: &[FileFilter]) -> Value {
    filters
        .iter()
        .map(|filter| json!({ "name": filter.name, "extensions": filter.extensions }))
        .collect()
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Doubles {
    // The script ------------------------------------------------------------------------------

    pub fn add_rules(&self, rules: Vec<DialogRule>) -> std::result::Result<(), String> {
        for rule in &rules {
            rule.check()?;
        }
        lock(&self.state).rules.extend(rules);
        Ok(())
    }

    /// Forgets the script, the failures and everything recorded.
    pub fn reset(&self) {
        *lock(&self.state) = State::default();
    }

    pub fn asked(&self) -> Vec<Asked> {
        lock(&self.state).asked.clone()
    }

    pub fn opened(&self) -> Vec<Opened> {
        lock(&self.state).opened.clone()
    }

    pub fn set_failures(&self, failures: Failures) {
        lock(&self.state).failures = failures;
    }

    /// How often the clipboard was read and written through the application.
    pub fn clipboard_uses(&self) -> (u64, u64) {
        let state = lock(&self.state);
        (state.clipboard_reads, state.clipboard_writes)
    }

    // The doubles -----------------------------------------------------------------------------

    pub fn message_box(&self, owner_id: OwnerId, message: &Message<'_>) -> bool {
        let mut state = lock(&self.state);
        let text = format!("{}\n{}", message.message, message.detail);
        let answer = state.answer(DialogKind::Message, message.title, &text);
        let confirmed = matches!(answer, Some(DialogAnswer::Confirm(true)));
        let buttons = match message.buttons {
            MessageButtons::Acknowledge => json!(["OK"]),
            MessageButtons::Choice { confirm, decline } => json!([confirm, decline]),
        };
        let sequence = state.next();
        state.record(Asked {
            sequence,
            kind: DialogKind::Message,
            owner_id,
            title: message.title.to_owned(),
            request: json!({ "message": message.message, "detail": message.detail, "buttons": buttons }),
            scripted: answer.is_some(),
            answer: json!({ "confirm": confirmed }),
        });
        confirmed
    }

    pub fn open_dialog(&self, owner_id: OwnerId, dialog: &OpenDialog) -> Result<Vec<PathBuf>> {
        let mut state = lock(&self.state);
        let title = dialog.title.clone().unwrap_or_default();
        let answer = state.answer(DialogKind::Open, &title, "");
        let result = match &answer {
            Some(DialogAnswer::Paths(paths)) if dialog.multiple => Ok(paths.clone()),
            // A picker for one thing returns one thing, whatever the script lists.
            Some(DialogAnswer::Paths(paths)) => Ok(paths.iter().take(1).cloned().collect()),
            Some(DialogAnswer::Error(message)) => Err(Error::internal(message.clone())),
            _ => Ok(Vec::new()),
        };
        let sequence = state.next();
        state.record(Asked {
            sequence,
            kind: DialogKind::Open,
            owner_id,
            title,
            request: json!({
                "defaultPath": dialog.default_path.as_deref().map(path_text),
                "filters": filters(&dialog.filters),
                "directories": dialog.directories,
                "multiple": dialog.multiple,
                "createDirectories": dialog.create_directories,
            }),
            scripted: answer.is_some(),
            answer: match &result {
                Ok(paths) => json!({ "paths": paths.iter().map(|path| path_text(path)).collect::<Vec<_>>() }),
                Err(error) => json!({ "error": error.to_string() }),
            },
        });
        result
    }

    pub fn save_dialog(&self, owner_id: OwnerId, dialog: &SaveDialog) -> Result<Option<PathBuf>> {
        let mut state = lock(&self.state);
        let title = dialog.title.clone().unwrap_or_default();
        let answer = state.answer(DialogKind::Save, &title, "");
        let result = match &answer {
            Some(DialogAnswer::Path(path)) => Ok(path.clone()),
            Some(DialogAnswer::Error(message)) => Err(Error::internal(message.clone())),
            _ => Ok(None),
        };
        let sequence = state.next();
        state.record(Asked {
            sequence,
            kind: DialogKind::Save,
            owner_id,
            title,
            request: json!({
                "defaultPath": dialog.default_path.as_deref().map(path_text),
                "filters": filters(&dialog.filters),
            }),
            scripted: answer.is_some(),
            answer: match &result {
                Ok(path) => json!({ "path": path.as_deref().map(path_text) }),
                Err(error) => json!({ "error": error.to_string() }),
            },
        });
        result
    }

    fn opened_record(&self, kind: &'static str, target: String, opened: bool) {
        let mut state = lock(&self.state);
        let sequence = state.next();
        if state.opened.len() < MAX_RECORDS {
            state.opened.push(Opened {
                sequence,
                kind,
                target,
                opened,
            });
        }
    }

    /// The shell has already refused everything that is not a web link.
    pub fn open_external(&self, url: &str) -> Result<()> {
        let fail = lock(&self.state).failures.open_external;
        self.opened_record("external", url.to_owned(), !fail);
        if fail {
            return Err(Error::unavailable("The system browser could not be opened."));
        }
        Ok(())
    }

    /// Answers as the shell does: only an existing directory named by an absolute path opens.
    pub fn open_path(&self, path: &Path) -> Result<()> {
        let fail = lock(&self.state).failures.open_path;
        let opened = !fail && path.is_absolute() && path.is_dir();
        self.opened_record("path", path_text(path), opened);
        if !opened {
            return Err(Error::operation_failed("The folder could not be opened."));
        }
        Ok(())
    }

    pub fn clipboard_access(&self, access: ClipboardAccess) -> Result<()> {
        let mut state = lock(&self.state);
        let fail = match access {
            ClipboardAccess::Read => {
                state.clipboard_reads += 1;
                state.failures.clipboard_read
            }
            ClipboardAccess::Write => {
                state.clipboard_writes += 1;
                state.failures.clipboard_write
            }
        };
        if fail {
            return Err(Error::internal(
                "The clipboard is not available (scripted by the test).",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(value: Value) -> DialogRule {
        serde_json::from_value(value).unwrap()
    }

    fn question() -> Message<'static> {
        Message {
            title: "Restore Git Workbench",
            message: "This window stopped responding.",
            detail: "Reload to restore your saved workspace.",
            buttons: MessageButtons::Choice {
                confirm: "Reload Window",
                decline: "Close Window",
            },
        }
    }

    #[test]
    fn a_dialog_without_a_script_is_cancelled_and_recorded() {
        let doubles = Doubles::default();
        assert!(!doubles.message_box(4, &question()));
        assert_eq!(
            doubles.open_dialog(4, &OpenDialog::default()).unwrap(),
            Vec::<PathBuf>::new()
        );
        assert_eq!(doubles.save_dialog(4, &SaveDialog::default()).unwrap(), None);

        let asked = doubles.asked();
        assert_eq!(asked.iter().map(|asked| asked.sequence).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(asked.iter().all(|asked| !asked.scripted && asked.owner_id == 4));
        assert_eq!(asked[0].title, "Restore Git Workbench");
        assert_eq!(
            asked[0].request,
            json!({
                "message": "This window stopped responding.",
                "detail": "Reload to restore your saved workspace.",
                "buttons": ["Reload Window", "Close Window"],
            })
        );
        assert_eq!(asked[0].answer, json!({ "confirm": false }));
        assert_eq!(asked[1].answer, json!({ "paths": [] }));
        assert_eq!(asked[2].answer, json!({ "path": null }));
    }

    #[test]
    fn the_first_matching_rule_answers_and_a_rule_for_once_is_used_up() {
        let doubles = Doubles::default();
        doubles
            .add_rules(vec![
                rule(json!({ "kind": "open", "titleIncludes": "Clone", "once": true, "answer": { "paths": ["/a"] } })),
                rule(json!({ "kind": "open", "answer": { "paths": ["/b", "/c"] } })),
                rule(json!({ "kind": "message", "messageIncludes": "stopped", "answer": { "confirm": true } })),
                rule(json!({ "kind": "save", "answer": { "path": "/out.patch" } })),
            ])
            .unwrap();

        let clone = OpenDialog {
            title: Some("Clone Into".into()),
            directories: true,
            ..OpenDialog::default()
        };
        assert_eq!(doubles.open_dialog(1, &clone).unwrap(), [PathBuf::from("/a")]);
        // The rule for once is gone; the general one answers, with one path for a single choice.
        assert_eq!(doubles.open_dialog(1, &clone).unwrap(), [PathBuf::from("/b")]);
        let many = OpenDialog {
            multiple: true,
            ..OpenDialog::default()
        };
        assert_eq!(
            doubles.open_dialog(1, &many).unwrap(),
            [PathBuf::from("/b"), PathBuf::from("/c")]
        );
        assert!(doubles.message_box(1, &question()));
        assert_eq!(
            doubles.save_dialog(1, &SaveDialog::default()).unwrap(),
            Some(PathBuf::from("/out.patch"))
        );
        assert!(doubles.asked().iter().all(|asked| asked.scripted));
        assert_eq!(doubles.asked()[0].request["directories"], json!(true));

        doubles.reset();
        assert!(doubles.asked().is_empty());
        assert!(!doubles.message_box(1, &question()));
    }

    #[test]
    fn a_scripted_failure_is_the_dialogs_own_error() {
        let doubles = Doubles::default();
        doubles
            .add_rules(vec![rule(
                json!({ "kind": "open", "answer": { "error": "No portal." } }),
            )])
            .unwrap();
        let error = doubles.open_dialog(1, &OpenDialog::default()).unwrap_err();
        assert!(error.to_string().contains("No portal."), "{error}");
        assert!(doubles.asked()[0].answer["error"].as_str().is_some());
    }

    #[test]
    fn a_rule_that_cannot_answer_its_kind_is_refused() {
        let doubles = Doubles::default();
        for value in [
            json!({ "kind": "message", "answer": { "paths": ["/a"] } }),
            json!({ "kind": "open", "answer": { "confirm": true } }),
            json!({ "kind": "save", "answer": { "paths": [] } }),
            json!({ "kind": "message", "answer": { "error": "x" } }),
            json!({ "kind": "open", "messageIncludes": "x", "answer": { "paths": [] } }),
        ] {
            assert!(doubles.add_rules(vec![rule(value.clone())]).is_err(), "{value}");
        }
        for value in [
            json!({ "kind": "open" }),
            json!({ "kind": "folder", "answer": { "paths": [] } }),
            json!({ "kind": "open", "answer": { "paths": [] }, "extra": 1 }),
            json!({ "kind": "open", "answer": { "paths": [], "confirm": true } }),
        ] {
            assert!(serde_json::from_value::<DialogRule>(value.clone()).is_err(), "{value}");
        }
    }

    #[test]
    fn what_is_handed_to_the_system_is_recorded_and_not_opened() {
        let doubles = Doubles::default();
        let directory = tempfile::tempdir().unwrap();
        doubles.open_external("https://example.com/pull/1").unwrap();
        doubles.open_path(directory.path()).unwrap();
        // As the shell: a file, a missing folder and a relative path do not open.
        assert!(doubles.open_path(&directory.path().join("missing")).is_err());
        assert!(doubles.open_path(Path::new("relative")).is_err());

        doubles.set_failures(Failures {
            open_external: true,
            open_path: true,
            ..Failures::default()
        });
        assert!(doubles.open_external("https://example.com/").is_err());
        assert!(doubles.open_path(directory.path()).is_err());

        let opened = doubles.opened();
        assert_eq!(
            opened
                .iter()
                .map(|opened| (opened.kind, opened.opened))
                .collect::<Vec<_>>(),
            [
                ("external", true),
                ("path", true),
                ("path", false),
                ("path", false),
                ("external", false),
                ("path", false)
            ]
        );
        assert_eq!(opened[0].target, "https://example.com/pull/1");
    }

    #[test]
    fn clipboard_uses_are_counted_and_can_be_made_to_fail() {
        let doubles = Doubles::default();
        doubles.clipboard_access(ClipboardAccess::Write).unwrap();
        doubles.set_failures(Failures {
            clipboard_read: true,
            ..Failures::default()
        });
        assert!(doubles.clipboard_access(ClipboardAccess::Read).is_err());
        doubles.clipboard_access(ClipboardAccess::Write).unwrap();
        assert_eq!(doubles.clipboard_uses(), (1, 2));
    }
}

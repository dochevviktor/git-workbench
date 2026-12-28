//! Records values for the contract conformance test.
//!
//! A Rust type that crosses IPC must serialize to exactly what the shared zod schema accepts. A
//! test calls [`sample`] with the schema's exported name and a real value; when the environment
//! variable `GW_CONTRACT_SAMPLES` names a directory the value is appended to a file there, and
//! `tests/contract/rust-samples.test.ts` parses every recorded value with that schema. Without the
//! variable the call only checks that the value serializes.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use serde_json::{json, Value};

fn directory() -> Option<&'static PathBuf> {
    static DIRECTORY: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIRECTORY
        .get_or_init(|| {
            std::env::var_os("GW_CONTRACT_SAMPLES")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .as_ref()
}

fn append(line: &Value) {
    static WRITER: Mutex<()> = Mutex::new(());
    let Some(directory) = directory() else {
        return;
    };
    let _guard = WRITER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::fs::create_dir_all(directory).expect("the sample directory can be created");
    let path = directory.join(format!("values-{}.jsonl", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("the sample file can be opened");
    writeln!(file, "{line}").expect("the sample can be written");
}

/// Records `value` as an instance of the zod schema exported as `schema`, for example
/// `"repositoryWorkingChangesSchema"`. Returns the serialized value for further assertions.
pub fn sample(schema: &str, value: &impl Serialize) -> Value {
    let value = serde_json::to_value(value).expect("a contract value serializes");
    append(&json!({ "schema": schema, "value": value }));
    value
}

/// Records an event payload against the contract's event channel.
pub fn event_sample(channel: &str, payload: &impl Serialize) -> Value {
    let payload = serde_json::to_value(payload).expect("an event payload serializes");
    append(&json!({ "channel": channel, "output": payload }));
    payload
}

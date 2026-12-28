//! The connection to the test.
//!
//! The application dials the loopback address its environment named and greets with the token it
//! was given; the test, which owns the listener, accepts only a connection that presents it. After
//! that the test sends one request per line and reads one answer per line:
//!
//! ```text
//! application -> test   {"hello":"git-workbench-e2e-control","protocol":1,"token":"<token>","pid":1234}
//! test -> application   {"id":1,"command":"windows.list","params":{}}
//! application -> test   {"id":1,"ok":true,"value":[...]}
//! test -> application   {"id":2,"command":"nothing"}
//! application -> test   {"id":2,"ok":false,"error":"unknown command: nothing"}
//! ```
//!
//! Requests are answered one at a time, in order, and no command waits for something a later
//! command would have to cause: the test polls. When the test closes the connection, or is gone,
//! the application quits.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use super::{commands, Endpoint, MARKER};
use crate::app::ShellApp;

const PROTOCOL: u32 = 1;
const CONNECT_LIMIT: Duration = Duration::from_secs(10);
/// A request is a few hundred bytes; a script of dialog answers is the longest.
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
/// How long a quit that the lost connection started may take before the process is ended.
const ORPHAN_QUIT_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    id: u64,
    command: String,
    #[serde(default)]
    params: Value,
}

/// The answer line of one request line.
pub(crate) fn answer(line: &str, run: impl FnOnce(&str, Value) -> Result<Value, String>) -> Value {
    // A request is an object. (A struct would also read from an array, member by member.)
    let parsed = serde_json::from_str::<Value>(line).and_then(|value| {
        if value.is_object() {
            serde_json::from_value::<Request>(value)
        } else {
            Err(serde::de::Error::custom("expected an object"))
        }
    });
    let request = match parsed {
        Ok(request) => request,
        Err(error) => return json!({ "id": null, "ok": false, "error": format!("not a request: {error}") }),
    };
    match run(&request.command, request.params) {
        Ok(value) => json!({ "id": request.id, "ok": true, "value": value }),
        Err(error) => json!({ "id": request.id, "ok": false, "error": error }),
    }
}

fn fail(reason: &dyn std::fmt::Display) -> ! {
    eprintln!("{MARKER}: {reason}");
    std::process::exit(70);
}

/// Greets and answers requests with `run` until the other side closes the connection.
fn serve(endpoint: &Endpoint, run: impl Fn(&str, Value) -> Result<Value, String>) -> std::io::Result<()> {
    let stream = TcpStream::connect_timeout(&endpoint.address, CONNECT_LIMIT)?;
    stream.set_nodelay(true)?;
    let mut writer = stream.try_clone()?;
    let mut send = move |value: &Value| -> std::io::Result<()> {
        let mut line = value.to_string();
        line.push('\n');
        writer.write_all(line.as_bytes())?;
        writer.flush()
    };
    send(&json!({
        "hello": MARKER,
        "protocol": PROTOCOL,
        "token": endpoint.token,
        "pid": std::process::id(),
    }))?;
    eprintln!("{MARKER}: connected to the controller at {}", endpoint.address);

    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let read = (&mut reader).take(MAX_REQUEST_BYTES).read_line(&mut line)?;
        if read == 0 {
            return Ok(());
        }
        if !line.ends_with('\n') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "a request is too long or was cut off",
            ));
        }
        send(&answer(&line, &run))?;
    }
}

/// Connects and answers requests on a thread of its own, until the test goes away.
pub fn start(endpoint: Endpoint, shell: Arc<ShellApp>) {
    let spawned = std::thread::Builder::new()
        .name("e2e-control".to_owned())
        .spawn(move || {
            match serve(&endpoint, |command, params| commands::run(&shell, command, params)) {
                Ok(()) => eprintln!("{MARKER}: the controller closed the connection; quitting"),
                Err(error) => eprintln!("{MARKER}: the connection to the controller failed ({error}); quitting"),
            }
            // A test build without its test has no one to answer its dialogs: it ends, first
            // the way a user would end it and then for certain.
            super::control().gates.reset();
            shell.request_quit();
            std::thread::sleep(ORPHAN_QUIT_LIMIT);
            std::process::exit(70);
        });
    if let Err(error) = spawned {
        fail(&error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_line_is_answered_under_its_id() {
        let run = |command: &str, params: Value| match command {
            "echo" => Ok(params),
            other => Err(format!("unknown command: {other}")),
        };
        assert_eq!(
            answer(r#"{"id":7,"command":"echo","params":{"a":[1,2]}}"#, run),
            json!({ "id": 7, "ok": true, "value": { "a": [1, 2] } })
        );
        // Parameters may be left out.
        assert_eq!(
            answer(r#"{"id":8,"command":"echo"}"#, run),
            json!({ "id": 8, "ok": true, "value": null })
        );
        assert_eq!(
            answer(r#"{"id":9,"command":"nothing"}"#, run),
            json!({ "id": 9, "ok": false, "error": "unknown command: nothing" })
        );
    }

    #[test]
    fn a_line_that_is_not_a_request_is_refused_without_running_anything() {
        for line in [
            "",
            "windows.list",
            r#"{"command":"echo"}"#,
            r#"{"id":"1","command":"echo"}"#,
            r#"{"id":1,"command":"echo","extra":true}"#,
            r#"[1,"echo"]"#,
        ] {
            let answered = answer(line, |_, _| panic!("ran a command for {line:?}"));
            assert_eq!(answered["ok"], json!(false), "{line}");
            assert_eq!(answered["id"], Value::Null, "{line}");
        }
    }

    #[test]
    fn the_application_greets_with_the_token_and_answers_until_the_test_hangs_up() {
        // The listener is the test's side.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = Endpoint {
            address: listener.local_addr().unwrap(),
            token: "0123456789abcdef0123456789abcdef".to_owned(),
        };
        let application = std::thread::spawn(move || {
            serve(&endpoint, |command, params| match command {
                "echo" => Ok(params),
                other => Err(format!("unknown command: {other}")),
            })
        });
        let (mut stream, peer) = listener.accept().unwrap();
        assert!(peer.ip().is_loopback());
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut read = || {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        assert_eq!(
            read(),
            json!({
                "hello": "git-workbench-e2e-control",
                "protocol": 1,
                "token": "0123456789abcdef0123456789abcdef",
                "pid": std::process::id(),
            })
        );
        stream
            .write_all(b"{\"id\":1,\"command\":\"echo\",\"params\":[1]}\n{\"id\":2,\"command\":\"x\"}\n")
            .unwrap();
        assert_eq!(read(), json!({ "id": 1, "ok": true, "value": [1] }));
        assert_eq!(read(), json!({ "id": 2, "ok": false, "error": "unknown command: x" }));
        // Hanging up ends the loop without an error.
        stream.shutdown(std::net::Shutdown::Both).unwrap();
        application.join().unwrap().unwrap();
    }

    #[test]
    fn a_request_that_never_ends_is_an_error_not_an_endless_read() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = Endpoint {
            address: listener.local_addr().unwrap(),
            token: "0123456789abcdef0123456789abcdef".to_owned(),
        };
        let application = std::thread::spawn(move || serve(&endpoint, |_, _| Ok(Value::Null)));
        let (mut stream, _) = listener.accept().unwrap();
        let chunk = vec![b'x'; 64 * 1024];
        // More than the limit without a line end. The application stops reading at the limit, so
        // a write may fail once it has hung up.
        for _ in 0..20 {
            if stream.write_all(&chunk).is_err() {
                break;
            }
        }
        assert_eq!(
            application.join().unwrap().unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}

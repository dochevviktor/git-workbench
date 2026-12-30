//! Git's side of the credential channel.
//!
//! Git starts this program as its credential helper for one operation. It forwards the request to
//! the broker that opened the channel and prints the answer for Git, which alone reads this
//! standard output. The desktop application plays this role itself when its first argument is
//! [`HELPER_ARGUMENT`]; nothing here needs an asynchronous runtime, a window or a profile.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::text::utf16_len;

/// The first argument that turns the application executable into the credential helper. Git
/// appends the operation (`get`, `store` or `erase`) after it.
pub const HELPER_ARGUMENT: &str = "--gw-credential-helper";
/// Names the socket path (a pipe name on Windows) of the channel.
pub const SOCKET_VARIABLE: &str = "GW_CREDENTIAL_SOCKET";
/// Carries the secret that proves a request comes from the operation the channel was opened for.
pub const NONCE_VARIABLE: &str = "GW_CREDENTIAL_NONCE";

/// Longest request or response of the channel, in UTF-16 code units.
pub(super) const MAX_MESSAGE_UNITS: usize = 8192;
/// How long either side waits for the other. Device OAuth renewal can use the provider's bounded
/// 10-second HTTP request.
pub(super) const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Get,
    Erase,
}

/// Runs the helper if this process was started as one, and returns its exit status. Returns
/// `None` when the first argument is not [`HELPER_ARGUMENT`].
pub fn run_from_process() -> Option<i32> {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next()? != HELPER_ARGUMENT {
        return None;
    }
    Some(entry(arguments.collect()))
}

/// [`run`] for a program that dispatches on its own first argument: `arguments` are the raw
/// arguments that follow [`HELPER_ARGUMENT`].
pub fn entry(arguments: Vec<OsString>) -> i32 {
    let arguments: Vec<String> = arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    run(&arguments)
}

/// Serves one credential helper invocation: `arguments` are those after [`HELPER_ARGUMENT`], the
/// request is read from standard input and the answer is written to standard output. Blocks until
/// done and returns the process exit status.
pub fn run(arguments: &[String]) -> i32 {
    let outcome = serve(
        arguments.first().map(String::as_str),
        |name| std::env::var_os(name),
        io::stdin().lock(),
        io::stdout().lock(),
    );
    match outcome {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

fn serve(
    action: Option<&str>,
    variable: impl Fn(&str) -> Option<OsString>,
    input: impl Read,
    mut output: impl Write,
) -> io::Result<()> {
    // Rejection is scoped to this operation. Never erase the application's saved account.
    let action = match action {
        Some("get") => Action::Get,
        Some("erase") => Action::Erase,
        _ => return Ok(()),
    };
    let set = |name: &str| variable(name).filter(|value| !value.is_empty());
    let (Some(address), Some(nonce)) = (set(SOCKET_VARIABLE), set(NONCE_VARIABLE)) else {
        return Ok(());
    };
    let Some(input) = read_request(input)? else {
        return Ok(());
    };
    let Some(context) = context(&input) else {
        return Ok(());
    };
    let request = json!({
        "nonce": nonce.to_string_lossy(),
        "context": context,
        "action": if action == Action::Erase { "reject" } else { "get" },
    });
    let response = exchange(address, format!("{request}\n"));
    if action == Action::Erase {
        return Ok(());
    }
    match credential(&response) {
        Some((username, password)) => write!(output, "username={username}\npassword={password}\n\n")?,
        None => output.write_all(b"quit=true\n\n")?,
    }
    output.flush()
}

/// Everything Git wrote, unless it is longer than a request may be.
fn read_request(input: impl Read) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    // One UTF-16 code unit needs at most three bytes of UTF-8; one byte more proves the excess.
    input.take(3 * MAX_MESSAGE_UNITS as u64 + 1).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok((utf16_len(&text) <= MAX_MESSAGE_UNITS).then(|| text.into_owned()))
}

/// The credential context Git described, or `None` when the description is malformed or is not
/// about HTTPS.
fn context(input: &str) -> Option<Value> {
    const FIELDS: [&str; 4] = ["protocol", "host", "path", "username"];
    let mut values: [Option<&str>; 4] = [None; 4];
    for line in input.split('\n') {
        if line.is_empty() {
            continue;
        }
        let separator = line.find('=').filter(|index| *index >= 1)?;
        // Git may send repeated capability[] / wwwauth[] fields. This helper implements only
        // username/password; ignore extensions without weakening duplicate context-field validation.
        let Some(field) = FIELDS.iter().position(|name| *name == &line[..separator]) else {
            continue;
        };
        if values[field].is_some() {
            return None;
        }
        values[field] = Some(&line[separator + 1..]);
    }
    if values[0] != Some("https") {
        return None;
    }
    let mut context = Map::new();
    context.insert("protocol".to_owned(), json!("https"));
    if let Some(host) = values[1] {
        context.insert("host".to_owned(), json!(host));
    }
    context.insert("path".to_owned(), json!(values[2].unwrap_or_default()));
    context.insert("username".to_owned(), json!(values[3].unwrap_or_default()));
    Some(Value::Object(context))
}

/// Sends the request and collects the broker's one-line answer. Any failure (no broker, a closed
/// or silent channel) yields whatever was received until then, which is no credential unless it
/// happens to be complete. An answer longer than a message may be is not read to its end and yields
/// nothing.
fn exchange(address: OsString, request: String) -> String {
    let (received, chunks) = mpsc::channel::<Vec<u8>>();
    // The transfer blocks in the operating system, so it runs beside the idle clock.
    std::thread::spawn(move || {
        let _ = transfer(&address, request.as_bytes(), &received);
    });
    let mut response = Vec::new();
    while let Ok(chunk) = chunks.recv_timeout(IDLE_TIMEOUT) {
        response.extend_from_slice(&chunk);
        if utf16_len(&String::from_utf8_lossy(&response)) > MAX_MESSAGE_UNITS {
            return String::new();
        }
        if response.contains(&b'\n') {
            break;
        }
    }
    String::from_utf8_lossy(&response).into_owned()
}

fn transfer(address: &OsStr, request: &[u8], received: &mpsc::Sender<Vec<u8>>) -> io::Result<()> {
    let mut channel = connect(address)?;
    channel.write_all(request)?;
    channel.flush()?;
    let mut buffer = [0_u8; 4096];
    loop {
        let read = channel.read(&mut buffer)?;
        if read == 0 || received.send(buffer[..read].to_vec()).is_err() {
            return Ok(());
        }
    }
}

#[cfg(unix)]
fn connect(address: &OsStr) -> io::Result<std::os::unix::net::UnixStream> {
    std::os::unix::net::UnixStream::connect(address)
}

#[cfg(windows)]
fn connect(address: &OsStr) -> io::Result<std::fs::File> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let started = std::time::Instant::now();
    loop {
        match std::fs::OpenOptions::new().read(true).write(true).open(address) {
            // Every instance of the pipe is serving another client for a moment.
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && started.elapsed() < IDLE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            outcome => return outcome,
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn connect(_address: &OsStr) -> io::Result<std::fs::File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "The credential channel is not available on this platform.",
    ))
}

/// The user name and password of a well-formed answer.
fn credential(response: &str) -> Option<(String, String)> {
    let value: Value = serde_json::from_str(response).ok()?;
    let username = value.get("username")?.as_str()?;
    let password = value.get("password")?.as_str()?;
    let valid_username = (1..=100).contains(&username.len())
        && username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    let valid_password =
        (10..=4096).contains(&password.len()) && password.bytes().all(|byte| (0x21..=0x7e).contains(&byte));
    (valid_username && valid_password).then(|| (username.to_owned(), password.to_owned()))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::path::Path;

    use super::*;
    use crate::testing::temporary_directory;

    const NONCE: &str = "0123456789abcdef";
    const GITHUB: &str = "protocol=https\nhost=github.com\npath=org/private.git\n\n";

    /// A broker that answers every connection with `answer` and reports the requests it received.
    fn broker(directory: &Path, answer: &'static str) -> (OsString, std::thread::JoinHandle<Vec<Value>>) {
        let address = directory.join("socket");
        let listener = UnixListener::bind(&address).unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut line = Vec::new();
                let mut byte = [0_u8; 1];
                while stream.read(&mut byte).unwrap_or(0) == 1 && byte[0] != b'\n' {
                    line.push(byte[0]);
                }
                if line == b"stop" {
                    break;
                }
                requests.push(serde_json::from_slice(&line).unwrap());
                let _ = stream.write_all(answer.as_bytes());
            }
            requests
        });
        (address.into_os_string(), handle)
    }

    fn finish(address: &OsStr, handle: std::thread::JoinHandle<Vec<Value>>) -> Vec<Value> {
        std::os::unix::net::UnixStream::connect(address)
            .unwrap()
            .write_all(b"stop\n")
            .unwrap();
        handle.join().unwrap()
    }

    fn helper(action: &str, address: &OsStr, input: &str) -> String {
        let mut output = Vec::new();
        let address = address.to_owned();
        serve(
            Some(action),
            move |name| match name {
                SOCKET_VARIABLE => Some(address.clone()),
                NONCE_VARIABLE => Some(NONCE.into()),
                _ => None,
            },
            input.as_bytes(),
            &mut output,
        )
        .unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn asks_the_broker_and_prints_the_credential_for_git() {
        let directory = temporary_directory("gw-helper-");
        let (address, handle) = broker(
            directory.path(),
            "{\"username\":\"fixture-user\",\"password\":\"synthetic_private_git_token\"}\n",
        );
        let input = "capability[]=authtype\ncapability[]=state\nprotocol=https\nhost=github.com\npath=org/private.git\nwwwauth[]=Basic realm=\"x\"\nwwwauth[]=Bearer\n\n";
        assert_eq!(
            helper("get", &address, input),
            "username=fixture-user\npassword=synthetic_private_git_token\n\n"
        );
        // A pinned user name is passed on; a missing path is sent as empty text.
        helper(
            "get",
            &address,
            "protocol=https\nhost=git.example:8443\nusername=someone\n",
        );
        // Rejection reaches the broker and prints nothing.
        assert_eq!(
            helper("erase", &address, &format!("{GITHUB}password=ignored-secret\n")),
            ""
        );
        let requests = finish(&address, handle);
        assert_eq!(
            requests,
            [
                json!({
                    "nonce": NONCE,
                    "context": { "protocol": "https", "host": "github.com", "path": "org/private.git", "username": "" },
                    "action": "get",
                }),
                json!({
                    "nonce": NONCE,
                    "context": { "protocol": "https", "host": "git.example:8443", "path": "", "username": "someone" },
                    "action": "get",
                }),
                json!({
                    "nonce": NONCE,
                    "context": { "protocol": "https", "host": "github.com", "path": "org/private.git", "username": "" },
                    "action": "reject",
                }),
            ]
        );
    }

    #[test]
    fn stays_silent_for_requests_it_does_not_serve() {
        let directory = temporary_directory("gw-helper-");
        let (address, handle) = broker(directory.path(), "null\n");
        // Storing is the application's business, and only HTTPS destinations are served.
        assert_eq!(helper("store", &address, GITHUB), "");
        assert_eq!(helper("", &address, GITHUB), "");
        assert_eq!(
            helper(
                "get",
                &address,
                "protocol=http\nhost=github.com\npath=org/private.git\n"
            ),
            ""
        );
        assert_eq!(helper("get", &address, "host=github.com\npath=org/private.git\n"), "");
        // Malformed lines and repeated context fields end the request.
        assert_eq!(helper("get", &address, "protocol=https\nnonsense\n"), "");
        assert_eq!(helper("get", &address, "protocol=https\n=value\n"), "");
        assert_eq!(
            helper(
                "get",
                &address,
                "protocol=https\nhost=github.com\nhost=evil.example\npath=org/private.git\n"
            ),
            ""
        );
        // An unknown field is ignored, but not when it makes the request longer than allowed.
        let padded = |length: usize| format!("{GITHUB}ignored={}\n", "x".repeat(length));
        assert_eq!(helper("get", &address, &padded(MAX_MESSAGE_UNITS)), "");
        assert_eq!(helper("get", &address, &padded(64)), "quit=true\n\n");
        // Without a channel there is nothing to ask.
        let mut output = Vec::new();
        serve(Some("get"), |_| None, GITHUB.as_bytes(), &mut output).unwrap();
        serve(
            Some("get"),
            |name| (name == SOCKET_VARIABLE).then(|| address.clone()),
            GITHUB.as_bytes(),
            &mut output,
        )
        .unwrap();
        serve(Some("get"), |_| Some(OsString::new()), GITHUB.as_bytes(), &mut output).unwrap();
        assert!(output.is_empty());
        assert_eq!(finish(&address, handle).len(), 1);
    }

    #[test]
    fn tells_git_to_stop_asking_when_no_credential_arrives() {
        let directory = temporary_directory("gw-helper-");
        let answers = [
            "null\n",
            "",
            "not json\n",
            "[]\n",
            "{\"username\":\"fixture-user\"}\n",
            "{\"username\":\"\",\"password\":\"synthetic_private_git_token\"}\n",
            "{\"username\":\"bad name\",\"password\":\"synthetic_private_git_token\"}\n",
            "{\"username\":\"fixture-user\",\"password\":\"\"}\n",
            "{\"username\":\"\",\"password\":\"\"}\n",
            "{\"username\":\"fixture-user\",\"password\":\"short\"}\n",
            "{\"username\":\"fixture-user\",\"password\":\"line\\nbreak-in-secret\"}\n",
            "{\"username\":\"fixture-user\",\"password\":7}\n",
        ];
        for (index, answer) in answers.into_iter().enumerate() {
            let nested = directory.path().join(format!("broker-{index}"));
            std::fs::create_dir(&nested).unwrap();
            let (address, handle) = broker(&nested, answer);
            assert_eq!(helper("get", &address, GITHUB), "quit=true\n\n", "{answer:?}");
            assert_eq!(helper("erase", &address, GITHUB), "", "{answer:?}");
            assert_eq!(finish(&address, handle).len(), 2);
        }
        // A channel that no longer exists is the same as no credential.
        let gone = directory.path().join("gone").into_os_string();
        assert_eq!(helper("get", &gone, GITHUB), "quit=true\n\n");
        assert_eq!(helper("erase", &gone, GITHUB), "");
    }

    #[test]
    fn accepts_only_printable_credentials_within_bounds() {
        let answer = |username: &str, password: &str| json!({ "username": username, "password": password }).to_string();
        assert_eq!(
            credential(&answer("a.b-c_D9", "!~printable")),
            Some(("a.b-c_D9".to_owned(), "!~printable".to_owned()))
        );
        assert!(credential(&answer(&"u".repeat(100), &"p".repeat(4096))).is_some());
        assert!(credential(&answer(&"u".repeat(101), &"p".repeat(10))).is_none());
        assert!(credential(&answer("user", &"p".repeat(4097))).is_none());
        assert!(credential(&answer("user", "has space 123")).is_none());
        assert!(credential(&answer("üser", "long-enough-secret")).is_none());
        assert!(credential(&answer("user", "sécret-long-enough")).is_none());
        // Extra members do not matter; the two that are printed do.
        assert!(credential(r#"{"username":"user","password":"long-enough-secret","more":1}"#).is_some());
    }

    #[test]
    fn an_answer_that_is_too_long_is_not_a_credential() {
        let directory = temporary_directory("gw-helper-");
        let credential = r#"{"username":"fixture-user","password":"synthetic_private_git_token""#;
        let padding = 2 * MAX_MESSAGE_UNITS;
        for (index, long) in [
            format!("{credential}\",\"padding\":\"{}\"}}\n", "x".repeat(padding)),
            // The credential is complete long before the answer ends.
            format!("{credential}\"}}{}\n", " ".repeat(padding)),
        ]
        .into_iter()
        .enumerate()
        {
            let nested = directory.path().join(format!("broker-{index}"));
            std::fs::create_dir(&nested).unwrap();
            let (address, handle) = broker(&nested, Box::leak(long.into_boxed_str()));
            assert_eq!(helper("get", &address, GITHUB), "quit=true\n\n", "{index}");
            assert_eq!(finish(&address, handle).len(), 1);
        }
    }
}

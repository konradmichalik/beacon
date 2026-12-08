//! The combined item through `/usr/bin/security`. An item created by Apple's
//! tool trusts that tool, which is the same for every release, so updates of
//! Beacon never ask for access again. The price: any process of the user can
//! read it the same way, which is why this backend is opt-in.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const TOOL: &str = "/usr/bin/security";
const TIMEOUT: Duration = Duration::from_secs(5);
/// `security` exits with this status when the item does not exist.
const ITEM_NOT_FOUND: i32 = 44;
/// `security -i` cuts an input line at about 4 KB.
const MAX_INPUT_LINE: usize = 4000;

pub(super) fn find_args(service: &str, account: &str) -> Vec<String> {
    ["find-generic-password", "-s", service, "-a", account, "-w"]
        .map(String::from)
        .to_vec()
}

pub(super) fn delete_args(service: &str, account: &str) -> Vec<String> {
    ["delete-generic-password", "-s", service, "-a", account]
        .map(String::from)
        .to_vec()
}

/// Writes go through `security -i`: the command line, which carries the secret,
/// arrives on stdin and never shows up in the process arguments (`ps`).
pub(super) fn add_args() -> Vec<String> {
    vec!["-i".to_string()]
}

pub(super) fn add_input(service: &str, account: &str, secret: &[u8]) -> Result<String, String> {
    if [service, account].iter().any(|name| {
        name.is_empty()
            || name.contains(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '\\')
    }) {
        return Err("the item name cannot be passed to the security tool".to_string());
    }
    let hex: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
    let line = format!("add-generic-password -U -s {service} -a {account} -X {hex}\n");
    if line.len() > MAX_INPUT_LINE {
        return Err("the tokens are too long to store through the security tool".to_string());
    }
    Ok(line)
}

pub(super) fn read(service: &str, account: &str) -> Result<Option<Vec<u8>>, String> {
    let (status, mut stdout) = run(&find_args(service, account), None)?;
    match status {
        Some(0) => {
            if stdout.last() == Some(&b'\n') {
                stdout.pop();
            }
            Ok(Some(decode_hex_output(stdout)))
        }
        Some(ITEM_NOT_FOUND) => Ok(None),
        other => Err(failure("read", other)),
    }
}

/// `security -i` may report success for a command it rejected, so the write
/// counts only once the item reads back as written.
pub(super) fn write(service: &str, account: &str, secret: &[u8]) -> Result<(), String> {
    let input = add_input(service, account, secret)?;
    match run(&add_args(), Some(&input))?.0 {
        Some(0) => {}
        other => return Err(failure("write", other)),
    }
    match read(service, account)? {
        Some(stored) if stored == secret => Ok(()),
        _ => Err("the security tool did not store the tokens".to_string()),
    }
}

/// `-w` prints data that is not plain text as hex. A bundle always starts with
/// `{`, so output that does not and is pure hex is such an answer.
fn decode_hex_output(output: Vec<u8>) -> Vec<u8> {
    let is_hex = !output.is_empty()
        && output.len().is_multiple_of(2)
        && output[0] != b'{'
        && output.iter().all(u8::is_ascii_hexdigit);
    if !is_hex {
        return output;
    }
    let digit = |byte: u8| (byte as char).to_digit(16).unwrap_or(0) as u8;
    output
        .chunks(2)
        .map(|pair| digit(pair[0]) << 4 | digit(pair[1]))
        .collect()
}

/// A missing item counts as removed.
pub(super) fn delete(service: &str, account: &str) -> Result<(), String> {
    match run(&delete_args(service, account), None)?.0 {
        Some(0) | Some(ITEM_NOT_FOUND) => Ok(()),
        other => Err(failure("delete", other)),
    }
}

fn failure(action: &str, status: Option<i32>) -> String {
    match status {
        Some(code) => format!("the security tool failed to {action} (exit {code})"),
        None => format!("the security tool was stopped while it tried to {action}"),
    }
}

/// Runs the tool and waits at most `TIMEOUT`, so a hung tool cannot stall the
/// poll loop. Stderr is dropped: it can echo the command line.
fn run(args: &[String], stdin: Option<&str>) -> Result<(Option<i32>, Vec<u8>), String> {
    let mut child = Command::new(TOOL)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start the security tool: {e}"))?;

    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        if let Err(e) = pipe.write_all(input.as_bytes()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("cannot talk to the security tool: {e}"));
        }
    }

    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => {
                let mut stdout = Vec::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = pipe.read_to_end(&mut stdout);
                }
                return Ok((status.code(), stdout));
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the security tool did not answer in time".to_string());
            }
            None => sleep(Duration::from_millis(20)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "ghp_secret123";

    #[test]
    fn the_secret_reaches_the_tool_only_through_stdin() {
        let secret = format!(r#"{{"github":{{"a":"{TOKEN}"}}}}"#);
        let input = add_input("com.beacon.notifications", "tokens", secret.as_bytes()).unwrap();

        let argument_lines = [
            add_args(),
            find_args("com.beacon.notifications", "tokens"),
            delete_args("com.beacon.notifications", "tokens"),
        ];
        for args in argument_lines {
            let joined = args.join(" ");
            assert!(!joined.contains(TOKEN));
            assert!(!joined.contains(
                &"ghp"
                    .bytes()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            ));
        }
        assert_eq!(add_args(), vec!["-i"]);
        assert!(
            input.starts_with("add-generic-password -U -s com.beacon.notifications -a tokens -X ")
        );
        assert!(input.ends_with('\n'));
    }

    #[test]
    fn hex_output_is_decoded_and_plain_output_is_kept() {
        assert_eq!(decode_hex_output(b"7b7d".to_vec()), b"{}");
        assert_eq!(decode_hex_output(b"{\"a\":1}".to_vec()), b"{\"a\":1}");
        assert_eq!(decode_hex_output(Vec::new()), b"");
        assert_eq!(decode_hex_output(b"abc".to_vec()), b"abc");
    }

    #[test]
    fn names_the_command_line_could_not_carry_are_refused() {
        assert!(add_input("my service", "a", b"{}").is_err());
        assert!(add_input("s", "a\"b", b"{}").is_err());
        assert!(add_input("s", "", b"{}").is_err());
    }

    #[test]
    fn the_secret_is_sent_as_hex() {
        let input = add_input("s", "a", b"{}").unwrap();

        assert_eq!(input, "add-generic-password -U -s s -a a -X 7b7d\n");
    }

    #[test]
    fn a_line_beyond_the_input_limit_is_refused() {
        let secret = vec![b'x'; 2000];

        assert!(add_input("s", "a", &secret).is_err());
        assert!(add_input("s", "a", &secret[..1900]).is_ok());
    }

    #[test]
    fn read_and_delete_name_the_item_and_ask_for_the_password_only() {
        assert_eq!(
            find_args("svc", "acc"),
            ["find-generic-password", "-s", "svc", "-a", "acc", "-w"]
        );
        assert_eq!(
            delete_args("svc", "acc"),
            ["delete-generic-password", "-s", "svc", "-a", "acc"]
        );
    }

    /// Runs the real tool against a throwaway item: `cargo test -- --ignored`.
    #[test]
    #[ignore = "talks to the real Keychain"]
    fn round_trip_against_the_real_tool() {
        let service = format!("com.beacon.test.{}", std::process::id());

        assert_eq!(read(&service, "tokens"), Ok(None));
        write(&service, "tokens", br#"{"github":{"a":"dummy"}}"#).unwrap();
        assert_eq!(
            read(&service, "tokens").unwrap().as_deref(),
            Some(&br#"{"github":{"a":"dummy"}}"#[..])
        );
        write(&service, "tokens", br#"{"github":{"a":"changed"}}"#).unwrap();
        assert_eq!(
            read(&service, "tokens").unwrap().as_deref(),
            Some(&br#"{"github":{"a":"changed"}}"#[..])
        );
        delete(&service, "tokens").unwrap();
        assert_eq!(read(&service, "tokens"), Ok(None));
        assert_eq!(delete(&service, "tokens"), Ok(()));
    }

    #[test]
    fn failures_name_the_action_but_never_the_output() {
        assert_eq!(
            failure("read", Some(1)),
            "the security tool failed to read (exit 1)"
        );
        assert!(failure("write", None).contains("stopped"));
    }
}

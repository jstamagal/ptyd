//! The JSON-lines mode end to end: one session started, driven, drawn and
//! stopped through `ptyd::stdio::serve`, as js drives it.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{Value, json};

struct Client {
    to: UnixStream,
    from: BufReader<UnixStream>,
}

impl Client {
    fn new() -> (Client, std::thread::JoinHandle<()>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let reader = theirs.try_clone().unwrap();
        let server = std::thread::spawn(move || {
            ptyd::stdio::serve(BufReader::new(reader), theirs).unwrap();
        });
        ours.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let from = BufReader::new(ours.try_clone().unwrap());
        (Client { to: ours, from }, server)
    }

    fn ask(&mut self, request: Value) -> Value {
        writeln!(self.to, "{request}").unwrap();
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}

#[test]
fn one_session_over_json_lines() {
    let dir = std::env::temp_dir().join(format!("ptyd-stdio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (mut c, server) = Client::new();

    let early = c.ask(json!({"view": {}}));
    assert_eq!(early["ok"], false);

    let started = c.ask(json!({"start": {
        "argv": ["/bin/bash", "--norc", "-i"], "command": "bash", "cwd": dir, "dir": dir.join("rec"),
        "env": {"PATH": "/usr/bin:/bin", "HOME": dir, "PS1": "$ "}, "cols": 60, "rows": 10,
    }}));
    assert_eq!(started["ok"], true, "{started}");
    assert!(started["pid"].as_i64().unwrap() > 1);
    assert!(started["exit"].is_null());

    let did = c.ask(json!({"do": {"actions": [{"text": "sleep 30; echo FINISHED\n"}, {"pause_ms": 300}, {"key": "ctrl-c"}, {"text": "echo rc=$?\n"}],
                                  "until": {"text": "rc="}}}));
    assert_eq!(did["ok"], true, "{did}");
    assert!(did["text"].as_str().unwrap().contains("rc=130"), "{did}");

    let shot = dir.join("shot.png");
    let drawn = c.ask(json!({"screenshot": {"path": shot}}));
    assert_eq!(drawn["ok"], true, "{drawn}");
    assert_eq!(&std::fs::read(&shot).unwrap()[..8], b"\x89PNG\r\n\x1a\n");

    let status = c.ask(json!({"status": {}}));
    assert!(status["text"].as_str().unwrap().contains("bash"), "{status}");

    let bad = c.ask(json!({"do": {"actions": [{"key": "ctrl-banana"}]}}));
    assert_eq!(bad["ok"], false);

    let stopped = c.ask(json!({"stop": {}}));
    assert_eq!(stopped["ok"], true, "{stopped}");
    server.join().unwrap();
}

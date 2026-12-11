use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use hyper_tungstenite::tungstenite::{connect, Message};
use rbx_dom_weak::types::Ref;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tempfile::{tempdir, TempDir};

use librojo::{
    serve_events::EVENT_PREFIX,
    web_api::{
        AssetsResponse, AssetsSocketPacket, ReadResponse, SerializeRequest, SerializeResponse,
        ServerInfoResponse, SocketPacket, SocketPacketType, StatusResponse, WriteRequest,
    },
    SessionId,
};
use rojo_insta_ext::RedactionMap;

use crate::rojo_test::io_util::{
    copy_recursive, get_working_dir_path, KillOnDrop, ROJO_PATH, SERVE_TESTS_PATH,
};

/// Convenience method to run a `rojo serve` test.
///
/// Test projects should be defined in the `serve-tests` folder; their filename
/// should be given as the first parameter.
///
/// The passed in callback is where the actual test body should go. Setup and
/// cleanup happens automatically.
pub fn run_serve_test(test_name: &str, callback: impl FnOnce(TestServeSession, RedactionMap)) {
    let _ = env_logger::try_init();

    let mut redactions = RedactionMap::default();

    let mut session = TestServeSession::new(test_name);
    let info = session.wait_to_come_online();

    redactions.intern(info.session_id);
    redactions.intern(info.root_instance_id);

    let mut settings = insta::Settings::new();

    let snapshot_path = Path::new(SERVE_TESTS_PATH)
        .parent()
        .unwrap()
        .join("serve-test-snapshots");

    settings.set_snapshot_path(snapshot_path);
    settings.set_sort_maps(true);
    settings.add_redaction(".serverVersion", "[server-version]");
    settings.bind(move || callback(session, redactions));
}

/// Represents a running Rojo serve session running in a temporary directory.
pub struct TestServeSession {
    // Drop order is important here: we want the process to be killed before the
    // directory it's operating on is destroyed.
    rojo_process: KillOnDrop,
    _dir: TempDir,

    port: usize,
    project_path: PathBuf,

    /// Every line the server prints to stdout, if its output is captured.
    stdout_lines: Option<Receiver<String>>,
}

impl TestServeSession {
    pub fn new(name: &str) -> Self {
        Self::start(name, &[], false, None)
    }

    /// Starts a server that prints events, with its stdout and stdin
    /// connected to the test instead of the terminal.
    pub fn new_with_events(name: &str) -> Self {
        Self::start(name, &["--events", "json"], true, None)
    }

    /// Like `new_with_events`, but on a port of the test's choosing, like one
    /// that is already taken.
    pub fn new_with_events_on_port(name: &str, port: usize) -> Self {
        Self::start(name, &["--events", "json"], true, Some(port))
    }

    /// Starts a server without events whose stdout is still captured, to
    /// check what it prints.
    pub fn new_with_captured_output(name: &str) -> Self {
        Self::start(name, &[], true, None)
    }

    fn start(name: &str, extra_args: &[&str], capture: bool, port: Option<usize>) -> Self {
        let working_dir = get_working_dir_path();

        let source_path = Path::new(SERVE_TESTS_PATH).join(name);
        let dir = tempdir().expect("Couldn't create temporary directory");
        let project_path = dir
            .path()
            .canonicalize()
            .expect("Couldn't canonicalize temporary directory path")
            .join(name);

        let source_is_file = fs::metadata(&source_path).unwrap().is_file();

        if source_is_file {
            fs::copy(&source_path, &project_path).expect("couldn't copy project file");
        } else {
            fs::create_dir(&project_path).expect("Couldn't create temporary project subdirectory");

            copy_recursive(&source_path, &project_path)
                .expect("Couldn't copy project to temporary directory");
        };

        // This is an ugly workaround for FSEvents sometimes reporting events
        // for the above copy operations, similar to this Stack Overflow question:
        // https://stackoverflow.com/questions/47679298/howto-avoid-receiving-old-events-in-fseventstream-callback-fsevents-framework-o
        // We'll hope that 100ms is enough for FSEvents to get whatever it is
        // out of its system.
        // TODO: find a better way to avoid processing these spurious events.
        #[cfg(target_os = "macos")]
        std::thread::sleep(Duration::from_millis(100));

        let port = port.unwrap_or_else(get_port_number);
        let port_string = port.to_string();

        let mut command = Command::new(ROJO_PATH);
        command
            .args([
                "serve",
                project_path.to_str().unwrap(),
                "--port",
                port_string.as_str(),
            ])
            .args(extra_args)
            .current_dir(working_dir);

        if capture {
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
        }

        let mut rojo_process = command.spawn().expect("Couldn't start Rojo");

        // Read on another thread, so that waiting for a line can time out.
        let stdout_lines = rojo_process.stdout.take().map(|stdout| {
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            });
            receiver
        });

        TestServeSession {
            rojo_process: KillOnDrop(rojo_process),
            _dir: dir,
            port,
            project_path,
            stdout_lines,
        }
    }

    /// Waits for the next event with the given name, skipping other events
    /// and anything else the server prints.
    pub fn wait_for_event(&self, name: &str) -> serde_json::Value {
        let lines = self
            .stdout_lines
            .as_ref()
            .expect("the server was not started with captured output");
        let deadline = Instant::now() + Duration::from_secs(20);

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = lines
                .recv_timeout(remaining)
                .unwrap_or_else(|_| panic!("the server did not send a {name} event in time"));

            let Some(json) = line.strip_prefix(EVENT_PREFIX) else {
                continue;
            };
            let event: serde_json::Value =
                serde_json::from_str(json).expect("event lines should hold JSON");
            assert!(
                event["time"].as_u64().is_some_and(|time| time > 0),
                "every event should say when it happened: {event}"
            );

            if event["event"] == name {
                return event;
            }
        }
    }

    /// Everything the server printed to stdout until now.
    pub fn stdout_so_far(&self) -> Vec<String> {
        self.stdout_lines
            .as_ref()
            .expect("the server was not started with captured output")
            .try_iter()
            .collect()
    }

    /// Sends a line to the server on stdin.
    pub fn write_stdin_line(&mut self, line: &str) {
        let stdin = self
            .rojo_process
            .0
            .stdin
            .as_mut()
            .expect("the server was not started with captured output");
        writeln!(stdin, "{line}").expect("Couldn't write to Rojo's stdin");
        stdin.flush().expect("Couldn't write to Rojo's stdin");
    }

    /// Waits for the server to stop by itself.
    pub fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(20);

        loop {
            if let Some(status) = self
                .rojo_process
                .0
                .try_wait()
                .expect("Couldn't wait on Rojo")
            {
                return status;
            }
            assert!(Instant::now() < deadline, "the server did not stop in time");
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn get_api_status(&self) -> StatusResponse {
        let url = format!("http://localhost:{}/api/status", self.port);
        let response = reqwest::blocking::get(url).expect("Failed to send request");

        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json"),
        );

        response
            .json()
            .expect("Server returned a malformed status response")
    }

    /// Opens the socket the plugin syncs over, like a plugin that says
    /// `query` about itself, or nothing if it's empty.
    pub fn connect_api_socket(&self, query: &str) -> ClientSocket {
        let separator = if query.is_empty() { "" } else { "?" };
        let url = format!(
            "ws://localhost:{}/api/socket/0{separator}{query}",
            self.port
        );

        let (socket, _response) = connect(url).expect("Couldn't connect to /api/socket");
        socket
    }

    pub fn path(&self) -> &Path {
        &self.project_path
    }

    pub fn port(&self) -> usize {
        self.port
    }

    /// Waits for the `rojo serve` server to come online with expontential
    /// backoff.
    pub fn wait_to_come_online(&mut self) -> ServerInfoResponse {
        const BASE_DURATION_MS: f32 = 30.0;
        const EXP_BACKOFF_FACTOR: f32 = 1.3;
        const MAX_TRIES: u32 = 5;

        for i in 1..=MAX_TRIES {
            match self.rojo_process.0.try_wait() {
                Ok(Some(status)) => panic!("Rojo process exited with status {}", status),
                Ok(None) => { /* The process is still running, as expected */ }
                Err(err) => panic!("Failed to wait on Rojo process: {}", err),
            }

            let info = match self.get_api_rojo() {
                Ok(info) => info,
                Err(err) => {
                    let retry_time_ms = BASE_DURATION_MS * (i as f32).powf(EXP_BACKOFF_FACTOR);
                    let retry_time = Duration::from_millis(retry_time_ms as u64);

                    log::info!("Server error, retrying in {:?}: {}", retry_time, err);
                    thread::sleep(retry_time);
                    continue;
                }
            };

            log::info!("Got session info: {:?}", info);

            return info;
        }

        panic!("Rojo server did not respond after {} tries.", MAX_TRIES);
    }

    pub fn get_api_rojo(&self) -> Result<ServerInfoResponse, reqwest::Error> {
        let url = format!("http://localhost:{}/api/rojo", self.port);
        let body = reqwest::blocking::get(url)?.bytes()?;

        Ok(deserialize_msgpack(&body).expect("Server returned malformed response"))
    }

    pub fn get_api_read(&self, id: Ref) -> Result<ReadResponse<'_>, reqwest::Error> {
        let url = format!("http://localhost:{}/api/read/{}", self.port, id);
        let body = reqwest::blocking::get(url)?.bytes()?;

        Ok(deserialize_msgpack(&body).expect("Server returned malformed response"))
    }

    pub fn get_api_socket_packet(
        &self,
        packet_type: SocketPacketType,
        cursor: u32,
    ) -> Result<SocketPacket<'static>, Box<dyn std::error::Error>> {
        let url = format!("ws://localhost:{}/api/socket/{}", self.port, cursor);

        let (mut socket, _response) = connect(url)?;

        // Wait for messages with a timeout
        let timeout = Duration::from_secs(10);
        let start = std::time::Instant::now();

        loop {
            if start.elapsed() > timeout {
                return Err("Timeout waiting for packet from WebSocket".into());
            }

            match socket.read() {
                Ok(Message::Binary(binary)) => {
                    let packet: SocketPacket = deserialize_msgpack(&binary)?;
                    if packet.packet_type != packet_type {
                        continue;
                    }

                    // Close the WebSocket connection now that we got what we were waiting for
                    let _ = socket.close(None);
                    return Ok(packet);
                }
                Ok(Message::Close(_)) => {
                    return Err("WebSocket closed before receiving messages".into());
                }
                Ok(_) => {
                    // Ignore other message types (ping, pong, text)
                    continue;
                }
                Err(hyper_tungstenite::tungstenite::Error::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    // No data available yet, sleep a bit and try again
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                Err(e) => {
                    return Err(e.into());
                }
            }
        }
    }

    pub fn post_api_serialize(
        &self,
        ids: &[Ref],
        session_id: SessionId,
    ) -> Result<reqwest::blocking::Response, reqwest::Error> {
        let client = reqwest::blocking::Client::new();
        let url = format!("http://localhost:{}/api/serialize", self.port);
        let body = serialize_msgpack(&SerializeRequest {
            session_id,
            ids: ids.to_vec(),
        })
        .unwrap();

        client.post(url).body(body).send()
    }

    /// Sends changes made in Studio to `/api/write`, like the plugin does
    /// with two-way sync and when Studio wins the initial sync.
    pub fn post_api_write(&self, request: &WriteRequest) -> reqwest::StatusCode {
        let client = reqwest::blocking::Client::new();
        let url = format!("http://localhost:{}/api/write", self.port);

        client
            .post(url)
            .body(serialize_msgpack(request).unwrap())
            .send()
            .expect("Failed to send request")
            .status()
    }

    pub fn get_api_assets(&self) -> Result<AssetsResponse, reqwest::Error> {
        let url = format!("http://localhost:{}/api/assets", self.port);
        let body = reqwest::blocking::get(url)?.bytes()?;

        Ok(deserialize_msgpack(&body).expect("Server returned malformed response"))
    }

    /// Lists the asset directories the way a plugin with the given place
    /// open does.
    pub fn get_api_assets_for_place(
        &self,
        place_id: u64,
    ) -> Result<AssetsResponse, reqwest::Error> {
        let url = format!(
            "http://localhost:{}/api/assets?placeId={place_id}",
            self.port
        );
        let body = reqwest::blocking::get(url)?.bytes()?;

        Ok(deserialize_msgpack(&body).expect("Server returned malformed response"))
    }

    /// Sends a request to one of the `/api/assets/*` endpoints and decodes the
    /// response, panicking if the server returned an error.
    pub fn post_api_assets<Req: Serialize, Res: DeserializeOwned>(
        &self,
        endpoint: &str,
        request: &Req,
    ) -> Res {
        let client = reqwest::blocking::Client::new();
        let url = format!("http://localhost:{}/api/assets/{}", self.port, endpoint);
        let response = client
            .post(url)
            .body(serialize_msgpack(request).unwrap())
            .send()
            .expect("Failed to send request");

        let status = response.status();
        let body = response.bytes().expect("Failed to read response");
        assert!(
            status.is_success(),
            "/api/assets/{endpoint} failed with {status}: {}",
            String::from_utf8_lossy(&body)
        );

        deserialize_msgpack(&body).expect("Server returned malformed response")
    }

    /// Waits for the first packet from `/api/assets/socket` that reports a
    /// change to an asset file.
    pub fn get_api_assets_socket_change(
        &self,
        cursor: u32,
    ) -> Result<AssetsSocketPacket, Box<dyn std::error::Error>> {
        let url = format!("ws://localhost:{}/api/assets/socket/{}", self.port, cursor);
        let (mut socket, _response) = connect(url)?;

        let timeout = Duration::from_secs(10);
        let start = std::time::Instant::now();

        loop {
            if start.elapsed() > timeout {
                return Err("Timeout waiting for an asset change".into());
            }

            match socket.read() {
                Ok(Message::Binary(binary)) => {
                    let packet: AssetsSocketPacket = deserialize_msgpack(&binary)?;
                    if !packet.changes.is_empty() {
                        let _ = socket.close(None);
                        return Ok(packet);
                    }
                }
                Ok(Message::Close(_)) => {
                    return Err("WebSocket closed before receiving messages".into());
                }
                Ok(_) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Sends a GET to `/api/rojo` with the given extra request headers and
    /// returns the full response. Used to exercise the Host/Origin allowlist that
    /// guards against DNS rebinding, including asserting that a rejection reveals
    /// nothing about the server.
    pub fn api_rojo_response_with_headers(
        &self,
        headers: &[(&str, &str)],
    ) -> reqwest::blocking::Response {
        let client = reqwest::blocking::Client::new();
        let url = format!("http://localhost:{}/api/rojo", self.port);

        let mut request = client.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }

        request.send().expect("Failed to send request")
    }

    /// Sends a POST to `/api/open/<id>` and returns the response status code.
    /// Used to verify that the local-only gate on `/api/open` admits loopback
    /// peers (the test harness always connects over loopback).
    pub fn api_open_status(&self, id: &str) -> reqwest::StatusCode {
        let client = reqwest::blocking::Client::new();
        let url = format!("http://localhost:{}/api/open/{}", self.port, id);

        client
            .post(url)
            .send()
            .expect("Failed to send request")
            .status()
    }
}

pub type ClientSocket = hyper_tungstenite::tungstenite::WebSocket<
    hyper_tungstenite::tungstenite::stream::MaybeTlsStream<std::net::TcpStream>,
>;

/// Closes a socket the way a plugin that disconnects does, and waits for the
/// server to close its side.
pub fn close_socket(mut socket: ClientSocket) {
    let _ = socket.close(None);
    while socket.read().is_ok() {}
}

fn serialize_msgpack<T: Serialize>(value: T) -> Result<Vec<u8>, rmp_serde::encode::Error> {
    let mut serialized = Vec::new();
    let mut serializer = rmp_serde::Serializer::new(&mut serialized)
        .with_human_readable()
        .with_struct_map();

    value.serialize(&mut serializer)?;

    Ok(serialized)
}

pub fn deserialize_msgpack<'a, T: Deserialize<'a>>(
    input: &'a [u8],
) -> Result<T, rmp_serde::decode::Error> {
    let mut deserializer = rmp_serde::Deserializer::new(input).with_human_readable();

    T::deserialize(&mut deserializer)
}

/// Probably-okay way to generate random enough port numbers for running the
/// Rojo live server.
///
/// If this method ends up having problems, we should add an option for Rojo to
/// use a random port chosen by the operating system and figure out a good way
/// to get that port back to the test CLI.
fn get_port_number() -> usize {
    static NEXT_PORT_NUMBER: AtomicUsize = AtomicUsize::new(35103);

    NEXT_PORT_NUMBER.fetch_add(1, Ordering::SeqCst)
}

/// Takes a SerializeResponse and creates an XML model out of the response.
///
/// Since the provided structure intentionally includes unredacted referents,
/// some post-processing is done to ensure they don't show up in the model.
pub fn serialize_to_xml_model(response: &SerializeResponse, redactions: &RedactionMap) -> String {
    let mut dom = rbx_binary::from_reader(response.model_contents.as_slice()).unwrap();
    // This makes me realize that maybe we need a `descendants_mut` iter.
    let ref_list: Vec<Ref> = dom.descendants().map(|inst| inst.referent()).collect();
    for referent in ref_list {
        let inst = dom.get_by_ref_mut(referent).unwrap();
        if let Some(id) = redactions.get_id_for_value(&inst.name) {
            inst.name = format!("id-{id}");
        }
    }

    let mut data = Vec::new();
    rbx_xml::to_writer_default(&mut data, &dom, dom.root().children()).unwrap();
    String::from_utf8(data).expect("rbx_xml should never produce invalid utf-8")
}

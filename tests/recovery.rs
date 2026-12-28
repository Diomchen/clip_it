use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn hold_port() -> TcpListener {
    loop {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        if !matches!(listener.local_addr().unwrap().port(), 42489 | 42491) {
            return listener;
        }
    }
}

struct Fixture {
    root: PathBuf,
    child: Option<Child>,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("clip-it-recovery-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        Self { root, child: None }
    }

    fn receiver(&self, port: u16) {
        let dir = self.root.join("receiver");
        fs::create_dir_all(&dir).unwrap();
        let settings = serde_json::json!({
            "device_name": "Receiver", "transfer_port": port,
            "clipboard_sync": false, "receive_policy": "trusted-only",
        });
        fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
    }

    fn start_receiver(&mut self) -> (std::net::SocketAddr, TcpStream) {
        let probe = hold_port();
        let addr = probe.local_addr().unwrap();
        self.receiver(addr.port());
        drop(probe);
        self.child = Some(
            self.cli("receiver")
                .arg("serve")
                .env("CLIP_IT_MANAGED_SERVICE", "1")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        let child = self.child.as_mut().unwrap();
        let ping = serde_json::json!({"type":"ping","data":{
            "version":4,"sender":{"id":Uuid::new_v4(),"name":"probe"}
        }});
        loop {
            // A TCP connect can succeed transiently while the port is being
            // handed off. Wait for this receiver's pong before starting a test.
            assert!(
                child.try_wait().unwrap().is_none(),
                "receiver exited during startup"
            );
            if let Ok(probe) = TcpStream::connect(addr)
                && probe
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .is_ok()
                && let Ok(pong) = try_exchange(probe, &ping)
                && pong["process_id"] == child.id()
                && pong["message"] == "pong"
            {
                let stream = TcpStream::connect(addr).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                return (addr, stream);
            }
            assert!(Instant::now() < deadline, "receiver did not start");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn cli(&self, device: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_clip-it"));
        command
            .env("CLIP_IT_LOOPBACK_ONLY", "1")
            .env("CLIP_IT_CONFIG_DIR", self.root.join(device))
            .env("CLIP_IT_DOWNLOAD_DIR", self.root.join("incoming"));
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn long_hostnames_do_not_prevent_startup_or_reset_device_identity() {
    let fixture = Fixture::new();
    let sender = fixture.root.join("sender");
    fs::create_dir(&sender).unwrap();
    let id = Uuid::new_v4();
    let prefix = "机".repeat(48);
    // Older builds persisted the raw hostname before validating its length.
    let identity = serde_json::json!({
        "id": id, "name": format!("{prefix}.example.local"), "transfer_port": 42490,
    });
    let path = sender.join("identity.json");
    fs::write(&path, identity.to_string()).unwrap();

    for _ in 0..2 {
        let result = fixture
            .cli("sender")
            .args(["trust", "list"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["id"], id.to_string());
        assert_eq!(saved["name"], prefix);
    }
}

#[test]
fn receiver_recovers_after_startup_port_conflict() {
    let mut fixture = Fixture::new();
    let blocker = hold_port();
    let port = blocker.local_addr().unwrap().port();
    fixture.receiver(port);
    assert!(
        fixture
            .cli("sender")
            .args(["trust", "list"])
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    let sender: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.root.join("sender/identity.json")).unwrap())
            .unwrap();
    assert!(
        fixture
            .cli("receiver")
            .args(["trust", "add", sender["id"].as_str().unwrap()])
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    fixture.child = Some(fixture.cli("receiver").arg("serve").spawn().unwrap());
    thread::sleep(Duration::from_millis(500));
    drop(blocker);
    let source = fixture.root.join("example.txt");
    fs::write(&source, "startup recovery").unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        assert!(
            fixture
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none(),
            "receiver exited instead of retrying"
        );
        let sent = fixture
            .cli("sender")
            .args(["send", "--to", &format!("127.0.0.1:{port}")])
            .arg(&source)
            .output()
            .unwrap();
        if sent.status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{}",
            String::from_utf8_lossy(&sent.stderr)
        );
        thread::sleep(Duration::from_millis(150));
    }
    let dest = fs::read_dir(fixture.root.join("incoming"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("example.txt");
    assert_eq!(fs::read_to_string(dest).unwrap(), "startup recovery");
}

#[test]
fn paired_device_can_be_found_without_udp_but_not_after_ip_reuse() {
    let mut fixture = Fixture::new();
    let (addr, stream) = fixture.start_receiver();
    let addr = addr.to_string();
    let pong = exchange(
        stream,
        serde_json::json!({"type":"ping","data":{
            "version":4,"sender":{"id":Uuid::new_v4(),"name":"sender"}
        }}),
    );
    let id = pong["receiver_id"].as_str().unwrap();
    assert_eq!(pong["process_id"], fixture.child.as_ref().unwrap().id());
    assert_eq!(pong["message"], "pong");
    let sender = fixture.root.join("sender");
    fs::create_dir(&sender).unwrap();
    for (saved_id, expected) in [(id.to_string(), true), (Uuid::new_v4().to_string(), false)] {
        let saved =
            serde_json::json!({"devices":[{"name":"Receiver", "id": saved_id, "addr": addr}]});
        fs::write(sender.join("paired-devices.json"), saved.to_string()).unwrap();
        let devices = fixture
            .cli("sender")
            .args(["devices", "--timeout", "0"])
            .output()
            .unwrap();
        assert!(
            devices.status.success(),
            "{}",
            String::from_utf8_lossy(&devices.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&devices.stdout).contains(&addr),
            expected,
            "must verify saved device identity, even without broadcasts"
        );
    }
}

#[test]
fn managed_receiver_exits_when_its_tray_disappears() {
    let mut fixture = Fixture::new();
    let blocker = hold_port();
    fixture.receiver(blocker.local_addr().unwrap().port());
    fixture.child = Some(
        fixture
            .cli("receiver")
            .arg("serve")
            .env("CLIP_IT_MANAGED_SERVICE", "1")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let child = fixture.child.as_mut().unwrap();
    thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none());
    drop(child.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(3);
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "orphaned receiver is still running"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn exchange(stream: TcpStream, request: serde_json::Value) -> serde_json::Value {
    try_exchange(stream, &request).unwrap()
}

fn try_exchange(
    mut stream: TcpStream,
    request: &serde_json::Value,
) -> std::io::Result<serde_json::Value> {
    let bytes = serde_json::to_vec(request)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > 1024 * 1024 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut response = vec![0; len];
    stream.read_exact(&mut response)?;
    Ok(serde_json::from_slice(&response)?)
}

#[test]
fn disabling_clipboard_sync_rejects_text_before_touching_clipboard() {
    let mut fixture = Fixture::new();
    let (_, stream) = fixture.start_receiver();
    let reply = exchange(
        stream,
        serde_json::json!({"type":"clipboard_text","data":{
            "version":4, "sender":{"id":Uuid::new_v4(),"name":"Sender"},
            "event_id":Uuid::new_v4(), "text":"hello Linux"
        }}),
    );
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["message"], "未开启文字同步或设备尚未配对");
}

#[test]
fn disabling_file_sync_rejects_clipboard_manifests_before_writing_files() {
    let mut fixture = Fixture::new();
    let (_, stream) = fixture.start_receiver();
    let sender_id = Uuid::new_v4();
    let devices = serde_json::json!({"devices":[{"id":sender_id,"name":"Sender"}]}).to_string();
    for file in ["paired-devices.json", "trusted-devices.json"] {
        fs::write(fixture.root.join("receiver").join(file), &devices).unwrap();
    }
    let reply = exchange(
        stream,
        serde_json::json!({"type":"file_transfer","data":{
            "version":4, "sender":{"id":sender_id,"name":"Sender"},
            "intent":"clipboard", "transfer_id":Uuid::new_v4(), "chunk_size":33554432,
            "files":[{"relative_path":"photo.png","size":12,"modified_millis":0,"kind":"file"}]
        }}),
    );
    assert_eq!(reply["ok"], false);
    assert_eq!(
        fs::read_dir(fixture.root.join("incoming")).unwrap().count(),
        0
    );
}

#[test]
fn editing_profile_preserves_active_sessions_and_updates_receive_policy() {
    let mut fixture = Fixture::new();
    let (addr, stream) = fixture.start_receiver();
    let sender = serde_json::json!({"id":Uuid::new_v4(), "name":"sender"});
    let trust = fixture.root.join("receiver/trusted-devices.json");
    fs::write(&trust, serde_json::json!({"devices":[sender]}).to_string()).unwrap();
    let transfer = Uuid::new_v4();
    let request = serde_json::json!({"type":"file_transfer","data":{
        "version":4, "sender":sender, "intent":"manual", "transfer_id":transfer,
        "chunk_size":33554432,
        "files":[{"relative_path":"empty.txt","size":0,"modified_millis":0,"kind":"file"}]
    }});
    assert_eq!(exchange(stream, request.clone())["ok"], true);
    fs::remove_file(trust).unwrap();
    let settings = serde_json::json!({"device_name":"Renamed", "transfer_port":addr.port(),
        "clipboard_sync":false, "receive_policy":"accept-all"});
    fs::write(
        fixture.root.join("receiver/settings.json"),
        settings.to_string(),
    )
    .unwrap();
    let connect = || {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
    };
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let pong = exchange(
            connect(),
            serde_json::json!({"type":"ping","data":{"version":4,"sender":sender}}),
        );
        if pong["name"] == "Renamed" {
            assert_eq!(pong["process_id"], fixture.child.as_ref().unwrap().id());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "receiver did not reload settings"
        );
        thread::sleep(Duration::from_millis(100));
    }
    let complete = serde_json::json!({"type":"complete_transfer","data":{
        "version":4,"sender":sender,"transfer_id":transfer
    }});
    assert_eq!(exchange(connect(), complete)["ok"], true);
    // The new receive policy applies to future transfers, even without trust.
    assert_eq!(exchange(connect(), request)["ok"], true);
}

#[test]
fn managed_receiver_requests_relaunch_on_port_change() {
    let mut fixture = Fixture::new();
    let (original, stream) = fixture.start_receiver();
    let new_port = hold_port().local_addr().unwrap().port();
    fixture.receiver(new_port);
    let deadline = Instant::now() + Duration::from_secs(6);
    let child = fixture.child.as_mut().unwrap();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "settings restart is not a crash");
            break;
        }
        assert!(Instant::now() < deadline, "receiver ignored new port");
        thread::sleep(Duration::from_millis(50));
    }
    drop(stream);
    assert!(TcpStream::connect(original).is_err());
}

#[test]
fn receiver_emits_sync_feedback_events_over_loopback_ipc() {
    let mut fixture = Fixture::new();
    let probe = hold_port();
    let addr = probe.local_addr().unwrap();
    fixture.receiver(addr.port());
    drop(probe);

    let feedback_socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    feedback_socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let feedback_port = feedback_socket.local_addr().unwrap().port();
    let token = Uuid::new_v4().simple().to_string();

    let sender = serde_json::json!({"id": Uuid::new_v4(), "name": "MacBook"});
    fs::write(
        fixture.root.join("receiver/trusted-devices.json"),
        serde_json::json!({"devices": [sender]}).to_string(),
    )
    .unwrap();

    fixture.child = Some(
        fixture
            .cli("receiver")
            .arg("serve")
            .env("CLIP_IT_MANAGED_SERVICE", "1")
            .env("CLIP_IT_TRAY_EVENT_PORT", feedback_port.to_string())
            .env("CLIP_IT_TRAY_EVENT_TOKEN", &token)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(8);
    let ping = serde_json::json!({"type":"ping","data":{
        "version":4,"sender":sender
    }});
    loop {
        if let Ok(probe_stream) = TcpStream::connect(addr)
            && probe_stream
                .set_read_timeout(Some(Duration::from_millis(500)))
                .is_ok()
            && let Ok(pong) = try_exchange(probe_stream, &ping)
            && pong["message"] == "pong"
        {
            break;
        }
        assert!(Instant::now() < deadline, "receiver did not start");
        thread::sleep(Duration::from_millis(50));
    }

    let connect = || {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
    };

    let transfer_id = Uuid::new_v4();
    let start_req = serde_json::json!({"type":"file_transfer","data":{
        "version":4, "sender":sender, "intent":"manual", "transfer_id":transfer_id,
        "chunk_size":33554432,
        "files":[{"relative_path":"photo.png","size":0,"modified_millis":0,"kind":"file"}]
    }});
    assert_eq!(exchange(connect(), start_req)["ok"], true);

    let mut buf = [0_u8; 4096];
    let (len, _) = feedback_socket.recv_from(&mut buf).unwrap();
    let started: serde_json::Value = serde_json::from_slice(&buf[..len]).unwrap();
    assert_eq!(started["token"], token);
    assert_eq!(started["event"]["kind"]["state"], "started");
    assert_eq!(started["event"]["direction"], "incoming");
    assert!(
        started["event"]["detail"]
            .as_str()
            .unwrap()
            .contains("MacBook")
    );

    let complete_req = serde_json::json!({"type":"complete_transfer","data":{
        "version":4,"sender":sender,"transfer_id":transfer_id
    }});
    assert_eq!(exchange(connect(), complete_req)["ok"], true);

    let (len, _) = feedback_socket.recv_from(&mut buf).unwrap();
    let succeeded: serde_json::Value = serde_json::from_slice(&buf[..len]).unwrap();
    assert_eq!(succeeded["token"], token);
    assert_eq!(succeeded["event"]["kind"]["state"], "succeeded");
    assert!(
        succeeded["event"]["detail"]
            .as_str()
            .unwrap()
            .contains("MacBook")
    );
}

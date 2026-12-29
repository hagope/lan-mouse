//! Exchange the regular Wayland clipboard at screen crossings. Clipboard I/O
//! runs separately so a slow selection owner cannot stall input or keepalives.
use lan_mouse_proto::{
    ProtoEvent,
    clipboard::{Assembly, MAX_TEXT, Packet, chunks},
};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell, collections::HashSet, io, process::Stdio, rc::Rc, sync::Arc, time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::mpsc,
    task::spawn_local,
    time::{Instant, sleep_until, timeout},
};
use webrtc_util::Conn;

type Connection = Arc<dyn Conn + Send + Sync>;
pub(crate) type Peers = Rc<RefCell<HashSet<String>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Controller,
    Remote,
}

enum Message {
    Enter,
    Leave,
    Datagram(Vec<u8>),
}

#[derive(Clone, Default)]
pub(crate) struct Clipboard(Option<mpsc::Sender<Message>>);

impl Clipboard {
    pub(crate) fn new(conn: Connection, peers: Peers, fingerprint: String, role: Role) -> Self {
        if !cfg!(target_os = "linux") || !peers.borrow().contains(&fingerprint) {
            return Self::default();
        }
        let (tx, mut rx) = mpsc::channel(128);
        spawn_local(async move {
            let mut session = Session::default();
            loop {
                let message = tokio::select! {
                    message = rx.recv() => {
                        let Some(message) = message else { break };
                        Some(message)
                    }
                    _ = sleep_until(session.retry_at), if session.retries > 0 => None,
                };
                if !peers.borrow().contains(&fingerprint) {
                    break;
                }
                match message {
                    Some(Message::Enter) if !session.active => {
                        session.active = true;
                        session.reset();
                        if role == Role::Remote {
                            session.visit += 1;
                            session.send(&conn, Pending::Ready).await;
                        }
                    }
                    Some(Message::Leave) if session.active => {
                        session.active = false;
                        session.stop_sending();
                        if role == Role::Remote && session.received {
                            let text = read().await;
                            if !text.is_empty() && Some(digest(&text)) != session.baseline {
                                session.send(&conn, Pending::Text(text)).await;
                            }
                            session.baseline = None;
                        }
                    }
                    Some(Message::Datagram(buf)) => {
                        if let Some(packet) = Packet::decode(&buf) {
                            session.receive(&conn, role, packet).await;
                        }
                    }
                    None => session.transmit(&conn).await,
                    _ => {}
                }
            }
        });
        Self(Some(tx))
    }

    pub(crate) fn event(&self, event: ProtoEvent) {
        let Some(tx) = &self.0 else { return };
        let message = match event {
            ProtoEvent::Enter(_) => Message::Enter,
            ProtoEvent::Leave(_) => Message::Leave,
            _ => return,
        };
        let _ = tx.try_send(message);
    }

    pub(crate) fn datagram(&self, bytes: &[u8]) {
        if let Some(tx) = &self.0 {
            let _ = tx.try_send(Message::Datagram(bytes.to_vec()));
        }
    }
}

enum Pending {
    Ready,
    Text(String),
}

// Keep a digest for comparison after handoff, not a copy of potentially
// sensitive text for the lifetime of a connection.
fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

struct Session {
    active: bool,
    visit: u32,
    received: bool,
    baseline: Option<[u8; 32]>,
    assembly: Assembly,
    pending: Option<Pending>,
    retries: u8,
    retry_at: Instant,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            active: false,
            visit: 0,
            received: false,
            baseline: None,
            assembly: Assembly::default(),
            pending: None,
            retries: 0,
            retry_at: Instant::now(),
        }
    }
}

impl Session {
    fn reset(&mut self) {
        self.stop_sending();
        self.received = false;
        self.baseline = None;
        self.assembly = Assembly::default();
    }

    fn stop_sending(&mut self) {
        self.pending = None;
        self.retries = 0;
    }

    async fn send(&mut self, conn: &Connection, pending: Pending) {
        self.pending = Some(pending);
        self.retries = 3;
        self.transmit(conn).await;
    }

    async fn transmit(&mut self, conn: &Connection) {
        match &self.pending {
            Some(Pending::Ready) => {
                let _ = conn.send(&Packet::Ready(self.visit).encode()).await;
            }
            Some(Pending::Text(text)) => {
                for chunk in chunks(self.visit, text) {
                    if conn.send(&chunk.encode()).await.is_err() {
                        break;
                    }
                }
            }
            None => return,
        }
        self.retries -= 1;
        self.retry_at = Instant::now() + Duration::from_millis(200);
        if self.retries == 0 {
            self.pending = None;
        }
    }

    async fn receive(&mut self, conn: &Connection, role: Role, packet: Packet<'_>) {
        match packet {
            Packet::Ready(id)
                if role == Role::Controller
                    && self.active
                    && self.baseline.is_none()
                    && id > self.visit =>
            {
                self.visit = id;
                let text = read().await;
                self.baseline = Some(digest(&text));
                self.send(conn, Pending::Text(text)).await;
            }
            Packet::Ack(id)
                if id == self.visit && matches!(self.pending, Some(Pending::Text(_))) =>
            {
                self.stop_sending();
            }
            Packet::Data { visit, index, .. }
                if visit != 0 && visit == self.visit && self.active == (role == Role::Remote) =>
            {
                if self.received {
                    // A lost ACK may cause a full resend. Never apply it twice.
                    if index == 0 {
                        let _ = conn.send(&Packet::Ack(visit).encode()).await;
                    }
                    return;
                }
                let Some(text) = self.assembly.push(packet) else {
                    return;
                };
                self.stop_sending();
                self.received = true;
                let _ = conn.send(&Packet::Ack(visit).encode()).await;
                match role {
                    Role::Controller => {
                        // A late return must not overwrite a newer local copy.
                        if let Some(original) = self.baseline.take() {
                            if !text.is_empty() && digest(&read().await) == original {
                                write(&text).await;
                            }
                        }
                    }
                    Role::Remote => {
                        self.baseline = Some(if text.is_empty() || !write(&text).await {
                            digest(&read().await)
                        } else {
                            digest(&text)
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

const IO_TIMEOUT: Duration = Duration::from_secs(1);

async fn read() -> String {
    let result = timeout(IO_TIMEOUT, async {
        let mut child = Command::new("wl-paste")
            .args(["--no-newline", "--type", "text"])
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(MAX_TEXT as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > MAX_TEXT || !child.wait().await?.success() {
            return Ok::<_, io::Error>(String::new());
        }
        Ok(String::from_utf8(bytes).unwrap_or_default())
    })
    .await;
    match result {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => {
            log::warn!("cannot read Wayland clipboard: {e}");
            String::new()
        }
        Err(_) => {
            log::warn!("Wayland clipboard read timed out");
            String::new()
        }
    }
}

async fn write(text: &str) -> bool {
    let result = timeout(IO_TIMEOUT, async {
        let mut child = Command::new("wl-copy")
            .args(["--type", "text/plain;charset=utf-8"])
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .await?;
        Ok::<_, io::Error>(child.wait().await?.success())
    })
    .await;
    if matches!(result, Ok(Ok(true))) {
        true
    } else {
        log::warn!("cannot write Wayland clipboard");
        false
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use lan_mouse_proto::Position;
    use tokio::{net::UdpSocket, task::LocalSet};

    #[tokio::test]
    async fn only_pinned_peers_negotiate_and_revocation_stops_retries() {
        LocalSet::new()
            .run_until(async {
                let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let destination = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                socket
                    .connect(destination.local_addr().unwrap())
                    .await
                    .unwrap();
                let conn: Connection = Arc::new(socket);
                let peers = Peers::new(HashSet::from(["trusted".to_owned()]).into());
                let unknown = Clipboard::new(
                    conn.clone(),
                    peers.clone(),
                    "other".into(),
                    Role::Controller,
                );
                assert!(unknown.0.is_none());

                let remote = Clipboard::new(conn, peers.clone(), "trusted".into(), Role::Remote);
                remote.event(ProtoEvent::Enter(Position::Left));
                remote.event(ProtoEvent::Enter(Position::Left));
                let mut buf = [0; 64];
                let len = timeout(Duration::from_secs(2), destination.recv(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(Packet::decode(&buf[..len]) == Some(Packet::Ready(1)));
                peers.borrow_mut().clear();
                timeout(Duration::from_secs(2), remote.0.unwrap().closed())
                    .await
                    .unwrap();
                assert_eq!(
                    destination.try_recv(&mut buf).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            })
            .await;
    }

    #[tokio::test]
    async fn stale_or_unsolicited_transfers_cannot_touch_the_clipboard() {
        let conn: Connection = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let mut session = Session {
            visit: 2,
            ..Default::default()
        };
        session
            .receive(&conn, Role::Controller, Packet::Ready(3))
            .await;
        assert_eq!(session.visit, 2);
        session.active = true;
        for (role, id) in [(Role::Remote, 1), (Role::Controller, 2)] {
            let data = chunks(id, "unexpected").next().unwrap();
            session.receive(&conn, role, data).await;
            assert!(!session.received);
        }
    }
}

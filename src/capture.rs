use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
    WindowIdentifier,
};
use input_event::{Event, KeyboardEvent, scancode};
use lan_mouse_proto::ProtoEvent;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::CancellationToken;

use crate::connect::LanMouseConnection;

const ENTER_TIMEOUT: Duration = Duration::from_secs(1);
// Heartbeats are sent every 500 ms. Allow four missed replies plus jitter.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_millis(2500);

pub(crate) struct Capture {
    cancellation_token: CancellationToken,
    request_tx: Sender<CaptureRequest>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
}

pub(crate) enum ICaptureEvent {
    /// a client was entered
    CaptureBegin(CaptureHandle),
    /// capture disabled
    CaptureDisabled,
    /// capture disabled
    CaptureEnabled,
    /// A (new) client was entered and acknowledged the connection.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is not triggered for unreachable clients and only
    /// when the capture was explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    /// The previously active client was left, i.e. capture
    /// was released for the given handle. Mirrors
    /// [`ICaptureEvent::ClientEntered`] for the leave side
    /// and fires on every release path (release-bind chord,
    /// remote `Leave`, explicit `Release` request, send
    /// failure, or destroy of the active capture), provided
    /// that the client was entered before.
    ClientLeft(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// Return edge for an incoming connection. Takes priority over an
    /// outgoing client on that edge only while the sender controls us.
    EnterOnly,
}

#[derive(Clone, Debug)]
enum CaptureRequest {
    /// capture must release the mouse
    Release,
    SetEntryFlash(bool),
    Incoming(CaptureHandle, bool),
    SetEdgeHighlightPx(u32),
    /// add a capture client
    Create(CaptureHandle, Position, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnection,
        release_bind: Vec<scancode::Linux>,
        edge_highlight_px: u32,
        window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
        notify_startup: Option<CancellationToken>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let capture_task = CaptureTask {
            active_client: None,
            incoming: None,
            edge_highlight_px,
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            event_tx,
            request_rx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            state: Default::default(),
            pending_keyboard: Vec::new(),
            window_identifier,
            notify_startup,
        };
        let task = spawn_local(capture_task.run());
        Self {
            cancellation_token,
            request_tx,
            task,
            event_rx,
        }
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(CaptureRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }

    pub(crate) fn create(
        &self,
        handle: CaptureHandle,
        pos: lan_mouse_ipc::Position,
        capture_type: CaptureType,
    ) {
        let pos = to_capture_pos(pos);
        self.request_tx
            .send(CaptureRequest::Create(handle, pos, capture_type))
            .expect("channel closed");
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Destroy(handle))
            .expect("channel closed");
    }

    pub(crate) fn set_edge_highlight_px(&self, px: u32) {
        let _ = self.request_tx.send(CaptureRequest::SetEdgeHighlightPx(px));
    }

    pub(crate) fn incoming(&self, handle: CaptureHandle, entered: bool) {
        let _ = self
            .request_tx
            .send(CaptureRequest::Incoming(handle, entered));
    }

    pub(crate) fn set_entry_flash(&self, visible: bool) {
        let _ = self.request_tx.send(CaptureRequest::SetEntryFlash(visible));
    }

    pub(crate) fn release(&self) {
        self.request_tx
            .send(CaptureRequest::Release)
            .expect("channel closed");
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }
}

/// debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr, $st:stmt) => {
        let exec = match $prev.get() {
            None => true,
            Some(instant) if instant.elapsed() > $dur => true,
            _ => false,
        };
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    incoming: Option<CaptureHandle>,
    edge_highlight_px: u32,
    active_client: Option<CaptureHandle>,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    conn: LanMouseConnection,
    event_tx: Sender<ICaptureEvent>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    request_rx: Receiver<CaptureRequest>,
    state: State,
    pending_keyboard: Vec<KeyboardEvent>,
    window_identifier: Arc<Mutex<Option<WindowIdentifier>>>,
    notify_startup: Option<CancellationToken>,
}

impl CaptureTask {
    fn add_capture(&mut self, handle: CaptureHandle, pos: Position, capture_type: CaptureType) {
        self.captures.push((handle, pos, capture_type));
        if capture_type == CaptureType::EnterOnly {
            self.incoming = Some(handle);
        }
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
        self.set_incoming(handle, false);
    }

    fn set_incoming(&mut self, handle: CaptureHandle, entered: bool) {
        if entered {
            self.incoming = Some(handle);
        } else if self.incoming == Some(handle) {
            self.incoming = None;
        }
    }

    fn is_default_capture_at(&self, pos: Position) -> bool {
        self.captures
            .iter()
            .any(|&(_, p, t)| p == pos && t == CaptureType::Default)
    }

    fn get_pos(&self, handle: CaptureHandle) -> Position {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .1
    }

    async fn run(mut self) {
        if let Some(startup) = self.notify_startup.clone() {
            tokio::select! {
                _ = startup.cancelled() => {}
                _ = self.cancellation_token.cancelled() => return,
            }
        }
        loop {
            if let Err(e) = self.do_capture().await {
                log::warn!("input capture exited: {e}");
            }
            loop {
                tokio::select! {
                    r = self.request_rx.recv() => match r.expect("channel closed") {
                        CaptureRequest::Reenable => break,
                        CaptureRequest::Incoming(h, entered) => self.set_incoming(h, entered),
                        CaptureRequest::SetEdgeHighlightPx(px) => self.edge_highlight_px = px,
                        CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                        CaptureRequest::Destroy(h) => self.remove_capture(h),
                        CaptureRequest::Release | CaptureRequest::SetEntryFlash(_) => { /* nothing to do */ }
                        CaptureRequest::SetReleaseBind(bind) => {
                            self.release_bind.borrow_mut().clone_from(&bind);
                        }
                    },
                    _ = self.cancellation_token.cancelled() => return,
                }
            }
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        /* allow cancelling capture request */
        let mut capture = tokio::select! {
            r = InputCapture::new(self.backend, self.window_identifier.clone()) => r?,
            _ = self.cancellation_token.cancelled() => return Ok(()),
        };

        capture.set_edge_highlight_px(self.edge_highlight_px);
        let _capture_guard = DropGuard::new(
            self.event_tx.clone(),
            ICaptureEvent::CaptureEnabled,
            ICaptureEvent::CaptureDisabled,
        );

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            capture.terminate().await?;
            return Err(e.into());
        }

        let r = self.do_capture_session(&mut capture).await;

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let captures = self.captures.clone();
        for (handle, pos, _type) in captures {
            tokio::select! {
                r = capture.create(handle, pos) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<(), InputCaptureError> {
        let mut deadline = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline), if self.active_client.is_some() => {
                    if let Some(handle) = self.active_client {
                        log::warn!("releasing capture: client {handle} timed out in {:?}", self.state);
                        self.release_capture_with(capture, self.state == State::WaitingForAck).await?;
                    }
                }
                event = capture.next() => match event {
                    Some(event) => {
                        let previous = self.active_client;
                        self.handle_capture_event(capture, event?).await?;
                        if self.active_client != previous && self.active_client.is_some() {
                            deadline = tokio::time::Instant::now() + ENTER_TIMEOUT;
                        }
                    }
                    None => return Ok(()),
                },
                (handle, event) = self.conn.recv() => {
                    if self.active_client != Some(handle) {
                        continue;
                    }
                    match event {
                        ProtoEvent::Pong(false) => {
                            log::warn!("releasing capture: client {handle} disabled emulation");
                            self.release_capture_with(capture, false).await?;
                        }
                        ProtoEvent::Pong(true) if self.state == State::Sending => {
                            deadline = tokio::time::Instant::now() + HEARTBEAT_TIMEOUT;
                        }
                        // connection acknowledged => set state to Sending
                        // (a late `Ack` may arrive after the client was already left)
                        ProtoEvent::Ack(_) => {
                            if self.state != State::Sending {
                                deadline = tokio::time::Instant::now() + HEARTBEAT_TIMEOUT;
                                log::info!("client {handle} acknowledged the connection!");
                                for key in std::mem::take(&mut self.pending_keyboard) {
                                    if let Err(e) = self.conn.send(ProtoEvent::Input(Event::Keyboard(key)), handle).await {
                                        log::warn!("failed to send initial keyboard state: {e}");
                                        self.release_capture_with(capture, false).await?;
                                        break;
                                    }
                                }
                                if self.active_client.is_none() {
                                    continue;
                                }
                                self.state = State::Sending;
                                self.event_tx
                                    .send(ICaptureEvent::ClientEntered(handle))
                                    .expect("channel closed");
                            }
                        }
                        // client disconnected
                        ProtoEvent::Leave(_) => {
                            if capture.active_pos().is_some() {
                                log::info!("releasing capture: left remote client device region");
                            }
                            self.release_capture(capture).await?;
                        },
                        _ => {}
                    }
                },
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    CaptureRequest::Reenable => { /* already active */ },
                    CaptureRequest::Incoming(h, entered) => self.set_incoming(h, entered),
                    CaptureRequest::Release => self.release_capture(capture).await?,
                    CaptureRequest::SetEntryFlash(visible) => capture.set_entry_flash(visible),
                    CaptureRequest::SetEdgeHighlightPx(px) => {
                        self.edge_highlight_px = px;
                        capture.set_edge_highlight_px(px);
                    }
                    CaptureRequest::Create(h, p, t) => {
                        self.add_capture(h, p, t);
                        capture.create(h, p).await?;
                    }
                    CaptureRequest::Destroy(h) => {
                        // If the capture we're tearing down is the
                        // currently-active one, treat this as a
                        // release for hook purposes. The release_capture
                        // path also clears active_client and flushes
                        // pressed-key state to the peer; without this,
                        // `cli deactivate` (or a hostname change
                        // re-creating the client) would skip leave_hook.
                        if self.active_client == Some(h) {
                            self.release_capture(capture).await?;
                        }
                        self.remove_capture(h);
                        capture.destroy(h).await?;
                    }
                    CaptureRequest::SetReleaseBind(bind) => {
                        self.release_bind.borrow_mut().clone_from(&bind);
                    }
                },
                _ = self.cancellation_token.cancelled() => break,
            }
        }
        Ok(())
    }

    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CaptureEvent),
    ) -> Result<(), CaptureError> {
        let (handle, event) = event;
        log::trace!("({handle}): {event:?}");

        if capture.keys_pressed(&self.release_bind.borrow()) {
            log::info!("releasing capture: release-bind pressed");
            return self.release_capture(capture).await;
        }

        let Some(&(_, pos, kind)) = self.captures.iter().find(|(h, ..)| *h == handle) else {
            return Ok(());
        };
        if event == CaptureEvent::Begin {
            // A shared edge produces a Begin for each handle, in registration
            // order. Return control on the existing connection, never start a
            // second, reverse capture for the very same crossing.
            if let Some(incoming) = self.incoming.filter(|&h| self.get_pos(h) == pos) {
                self.event_tx
                    .send(ICaptureEvent::CaptureBegin(incoming))
                    .expect("channel closed");
                capture.set_entry_flash(false);
                return self.release_capture(capture).await;
            }
            if kind == CaptureType::Default {
                self.event_tx
                    .send(ICaptureEvent::CaptureBegin(handle))
                    .expect("channel closed");
            } else if !self.is_default_capture_at(pos) {
                return capture.release().await;
            }
        }
        if kind == CaptureType::EnterOnly {
            return Ok(());
        }

        // activated a new client
        if event == CaptureEvent::Begin && Some(handle) != self.active_client {
            self.pending_keyboard.clear();
            self.state = State::WaitingForAck;
            self.active_client.replace(handle);
        }

        // Focus events may already be queued when a failed Enter releases capture.
        if self.active_client != Some(handle) {
            return Ok(());
        }

        let opposite_pos = to_proto_pos(pos.opposite());

        let event = match event {
            CaptureEvent::Begin => ProtoEvent::Enter(opposite_pos),
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => {
                    // Wayland sends held keys and XKB state as soon as we
                    // gain focus, often before the first network round trip.
                    if let Event::Keyboard(key) = e {
                        if self.pending_keyboard.len() >= 64 {
                            log::warn!("releasing capture: keyboard queue full waiting for peer");
                            return self.release_capture(capture).await;
                        }
                        self.pending_keyboard.push(key);
                    }
                    ProtoEvent::Enter(opposite_pos)
                }
                State::Sending => ProtoEvent::Input(e),
            },
        };

        if let Err(e) = self.conn.send(event, handle).await {
            const DUR: Duration = Duration::from_millis(500);
            debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
            // Funnel through release_capture so the leave_hook
            // fires and active_client is cleared (without this the
            // active_client field would stay stale until the next
            // Begin from a different handle). The send just failed, so
            // skip the key-up/Leave messages: they fail the same way and
            // each logs a warning on every edge crossing.
            self.release_capture_with(capture, false).await?;
        }
        Ok(())
    }

    async fn release_capture(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        self.release_capture_with(capture, true).await
    }

    async fn release_capture_with(
        &mut self,
        capture: &mut InputCapture,
        notify_peer: bool,
    ) -> Result<(), CaptureError> {
        self.pending_keyboard.clear();
        // Always unlock locally before doing any network cleanup.
        let held = capture.take_pressed_keys();
        capture.release().await?;
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            // Surface the leave to the service layer so it can fire
            // the per-client leave_hook. Sent before the network
            // teardown below so we never race against the peer
            // disappearing. Without an `Ack` it was never entered.
            if std::mem::take(&mut self.state) == State::Sending {
                self.event_tx
                    .send(ICaptureEvent::ClientLeft(handle))
                    .expect("channel closed");
            }
            if !notify_peer {
                return Ok(());
            }
            // Synthesize key-up events for every key still held in the
            // capture's pressed_keys set BEFORE sending Leave. Without
            // this, pressing the release-bind chord (typically all four
            // modifiers) leaves the peer with phantom held modifiers:
            // the down events were forwarded while capture was active,
            // but the matching up events arrive after the local tap
            // flips to passthrough and never reach the peer. The peer
            // then runs every subsequent keystroke through those held
            // mods until its watchdog times out (1+ s) or our Leave
            // arrives — and Leave can be lost over UDP/DTLS.
            for key in held {
                let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 0,
                }));
                if let Err(e) = self.conn.send(key_up, handle).await {
                    log::warn!("failed to send key-up to client {handle}: {e}");
                }
            }
            // Reset the modifier mask too. The peer's input-emulation
            // layer keeps a separate XKB-style modifier state that's
            // updated by KeyboardEvent::Modifiers, distinct from the
            // pressed_keys set drained above. Without this, an
            // already-locked CapsLock would survive the release.
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = self.conn.send(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            log::info!("sending Leave event to client {handle}");
            if let Err(e) = self.conn.send(ProtoEvent::Leave(0), handle).await {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
        Ok(())
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// waiting for connection
    #[default]
    WaitingForAck,
    /// connected
    Sending,
}

fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

fn to_proto_pos(pos: input_capture::Position) -> lan_mouse_proto::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_proto::Position::Left,
        input_capture::Position::Right => lan_mouse_proto::Position::Right,
        input_capture::Position::Top => lan_mouse_proto::Position::Top,
        input_capture::Position::Bottom => lan_mouse_proto::Position::Bottom,
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        self.tx
            .send(self.on_drop.take().expect("item"))
            .expect("channel closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{client::ClientManager, clipboard::Peers};
    use webrtc_dtls::crypto::Certificate;

    #[tokio::test]
    async fn shared_edge_returns_once_then_allows_outgoing_capture() {
        for incoming_first in [true, false] {
            tokio::task::LocalSet::new()
                .run_until(check_shared_edge(incoming_first))
                .await;
        }
    }

    async fn check_shared_edge(incoming_first: bool) {
        let (event_tx, mut events) = channel();
        let (_, request_rx) = channel();
        let mut task = CaptureTask {
            incoming: None,
            active_client: None,
            backend: Some(input_capture::Backend::Dummy),
            edge_highlight_px: 0,
            cancellation_token: CancellationToken::new(),
            captures: vec![],
            conn: LanMouseConnection::new(
                Certificate::generate_self_signed(vec!["test".into()]).unwrap(),
                ClientManager::default(),
                Peers::default(),
            ),
            event_tx,
            release_bind: Rc::new(RefCell::new(vec![scancode::Linux::KeyLeftCtrl])),
            request_rx,
            state: State::default(),
            pending_keyboard: vec![],
            window_identifier: Arc::new(Mutex::new(None)),
            notify_startup: None,
        };
        let mut capture = InputCapture::new(task.backend, task.window_identifier.clone())
            .await
            .unwrap();
        let mut edges = [(1, CaptureType::Default), (2, CaptureType::EnterOnly)];
        if incoming_first {
            edges.reverse();
        }
        for (id, kind) in edges {
            task.add_capture(id, Position::Left, kind);
            capture.create(id, Position::Left).await.unwrap();
        }
        // Dummy begins at the left edge. Both handles share this one event.
        let first = capture.next().await.unwrap().unwrap();
        task.handle_capture_event(&mut capture, first)
            .await
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(ICaptureEvent::CaptureBegin(2))
        ));
        assert_eq!(task.active_client, None);
        assert_eq!(capture.active_pos(), None);
        let next = capture.next().await.unwrap().unwrap();
        assert_ne!(next.1, CaptureEvent::Begin);

        task.set_incoming(2, false);
        task.handle_capture_event(&mut capture, (1, CaptureEvent::Begin))
            .await
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(ICaptureEvent::CaptureBegin(1))
        ));
    }
}

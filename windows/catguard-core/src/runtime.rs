//! Runs the coordinator on its own thread and connects it to everything else.

use crate::coordinator::{Command, Coordinator, Event, Snapshot};
use crate::input_guard::InputNotification;
use crate::webhook::dispatcher::DispatcherEvent;
use crate::webhook::messages::{GuardRequest, GuardResponse, StatusResponse};
use crate::webhook::server::RequestHandler;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Long enough for the coordinator to restart the listener and store a secret.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

enum Message {
    Event(Event),
    Shutdown,
}

/// Sends events to the coordinator from any thread.
#[derive(Clone)]
pub struct EventSender(Sender<Message>);

pub struct EventReceiver(Receiver<Message>);

pub fn channel() -> (EventSender, EventReceiver) {
    let (sender, receiver) = mpsc::channel();
    (EventSender(sender), EventReceiver(receiver))
}

impl EventSender {
    /// Events that arrive after shutdown have nothing left to act on.
    fn send(&self, event: Event) {
        let _ = self.0.send(Message::Event(event));
    }

    pub fn command(&self, command: Command) {
        self.send(Event::Command(command));
    }

    pub fn input(&self, notification: InputNotification) {
        self.send(Event::Input(notification));
    }

    pub fn dispatcher(&self, event: DispatcherEvent) {
        self.send(Event::Dispatcher(event));
    }

    /// Runs a command that replies. `None` if the coordinator is gone or stuck.
    pub fn ask<T>(&self, command: impl FnOnce(Sender<T>) -> Command) -> Option<T> {
        self.request(|reply| Event::Command(command(reply)))
    }

    fn request<T>(&self, event: impl FnOnce(Sender<T>) -> Event) -> Option<T> {
        let (sender, receiver) = mpsc::channel();
        self.send(event(sender));
        receiver.recv_timeout(REPLY_TIMEOUT).ok()
    }
}

impl RequestHandler for EventSender {
    fn guard(&self, request: GuardRequest, generation: u64) -> Option<GuardResponse> {
        self.request(|reply| Event::GuardRequested(request, generation, reply))
            .flatten()
    }

    fn status(&self, generation: u64) -> Option<StatusResponse> {
        self.request(|reply| Event::StatusRequested(generation, reply))
            .flatten()
    }

    fn listener_failed(&self, message: String) {
        self.send(Event::ListenerFailed(message));
    }
}

pub struct Runtime {
    events: EventSender,
    snapshot: Arc<Mutex<Arc<Snapshot>>>,
    thread: JoinHandle<()>,
}

impl Runtime {
    /// `on_change` runs on the coordinator's thread after each visible change, and
    /// must not wait for the coordinator.
    pub fn start(
        mut coordinator: Coordinator,
        events: EventSender,
        receiver: EventReceiver,
        on_change: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let snapshot = Arc::new(Mutex::new(Arc::new(coordinator.snapshot())));
        let shared = Arc::clone(&snapshot);
        let thread = thread::Builder::new()
            .name("coordinator".to_owned())
            .spawn(move || {
                while next(&mut coordinator, &receiver.0) {
                    let latest = coordinator.snapshot();
                    let mut current = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    if **current != latest {
                        *current = Arc::new(latest);
                        drop(current);
                        on_change();
                    }
                }
                coordinator.shutdown();
            })?;
        Ok(Self {
            events,
            snapshot,
            thread,
        })
    }

    pub fn events(&self) -> &EventSender {
        &self.events
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snapshot_reader()()
    }

    /// Reads the latest snapshot from another thread, even after shutdown.
    pub fn snapshot_reader(&self) -> impl Fn() -> Arc<Snapshot> + Send + 'static {
        let snapshot = Arc::clone(&self.snapshot);
        move || Arc::clone(&snapshot.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Restores input, then waits for the bounded webhook cleanup.
    pub fn shutdown(self) {
        let _ = self.events.0.send(Message::Shutdown);
        // A panic there has already ended the process in release builds.
        let _ = self.thread.join();
    }
}

/// Handles one event or timer. Returns `false` once it is time to shut down.
fn next(coordinator: &mut Coordinator, receiver: &Receiver<Message>) -> bool {
    let message = match coordinator.next_tick_delay(Instant::now()) {
        Some(delay) => receiver.recv_timeout(delay),
        None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
    };
    match message {
        Ok(Message::Event(event)) => coordinator.handle(event, Instant::now()),
        Err(RecvTimeoutError::Timeout) => {}
        Ok(Message::Shutdown) | Err(RecvTimeoutError::Disconnected) => return false,
    }
    // Also after events, so that a busy keyboard cannot postpone a due timer.
    coordinator.tick(Instant::now());
    true
}

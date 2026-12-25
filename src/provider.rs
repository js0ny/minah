use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::Duration;

use crate::contract::{
    Capabilities, HarnessEvent, InteractionResponse, ProviderId, ProviderStatus,
    SessionConfigPatch, SessionFilter, SessionId, SessionSpec, SessionSummary, TurnInput,
    TurnReceipt,
};
use crate::error::HarnessError;

pub struct EventReceiver {
    rx: mpsc::Receiver<HarnessEvent>,
}

impl EventReceiver {
    pub fn new(rx: mpsc::Receiver<HarnessEvent>) -> Self {
        Self { rx }
    }

    pub fn recv(&self) -> Result<HarnessEvent, mpsc::RecvError> {
        self.rx.recv()
    }

    pub fn try_recv(&self) -> Result<HarnessEvent, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<HarnessEvent, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    pub fn into_inner(self) -> mpsc::Receiver<HarnessEvent> {
        self.rx
    }
}

impl IntoIterator for EventReceiver {
    type Item = HarnessEvent;
    type IntoIter = mpsc::IntoIter<HarnessEvent>;

    fn into_iter(self) -> Self::IntoIter {
        self.rx.into_iter()
    }
}

pub trait HarnessProvider: Send + Sync {
    fn id(&self) -> &ProviderId;

    fn capabilities(&self) -> Capabilities;

    fn probe(&self) -> Result<ProviderStatus, HarnessError>;

    fn list_native_sessions(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionSummary>, HarnessError>;

    fn read_history(&self, session_id: &SessionId) -> Result<Vec<HarnessEvent>, HarnessError>;

    fn open_session(
        &self,
        spec: SessionSpec,
    ) -> Result<(Box<dyn HarnessSession>, EventReceiver), HarnessError>;
}

pub trait HarnessSession: Send + Sync {
    fn session_id(&self) -> &SessionId;

    fn send_turn(&self, input: TurnInput) -> Result<TurnReceipt, HarnessError>;

    fn interrupt(&self) -> Result<(), HarnessError>;

    fn respond_interaction(&self, resp: InteractionResponse) -> Result<(), HarnessError>;

    fn update_config(&self, patch: SessionConfigPatch) -> Result<(), HarnessError>;

    fn send_extension(
        &self,
        namespace: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, HarnessError>;

    /// Ends the session. `Closed` is the last event: the stream then disconnects, even while the
    /// session is still held.
    fn close(&self) -> Result<(), HarnessError>;

    /// `close` without waiting for the provider to exit by itself, for one that is stuck.
    fn terminate(&self) -> Result<(), HarnessError> {
        self.close()
    }
}

#[derive(Default)]
pub struct ProviderRegistry {
    providers: BTreeMap<ProviderId, Box<dyn HarnessProvider>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, provider: Box<dyn HarnessProvider>) {
        self.providers.insert(provider.id().clone(), provider);
    }

    pub fn get(&self, id: &ProviderId) -> Option<&dyn HarnessProvider> {
        self.providers.get(id).map(Box::as_ref)
    }

    pub fn list(&self) -> impl Iterator<Item = &dyn HarnessProvider> {
        self.providers.values().map(Box::as_ref)
    }

    pub fn ids(&self) -> Vec<ProviderId> {
        self.providers.keys().cloned().collect()
    }
}

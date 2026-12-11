//! Both owners can stop maintenance: session reconfiguration and foreground exit.
use super::*;

#[derive(Clone)]
pub(super) struct WorkerStop {
    pub(super) session: watch::Receiver<Option<StopCause>>,
    pub(super) foreground: watch::Receiver<bool>,
}

impl WorkerStop {
    pub(super) fn is_stopping(&self) -> bool {
        self.session.borrow().is_some()
            || *self.foreground.borrow()
            || self.session.has_changed().is_err()
            || self.foreground.has_changed().is_err()
    }

    pub(super) async fn cancelled(&mut self) {
        if self.is_stopping() {
            return;
        }
        tokio::select! {
            _ = self.session.changed() => {},
            _ = self.foreground.changed() => {},
        }
    }
}

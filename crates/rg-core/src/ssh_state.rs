//! Whether this process serves Git over SSH.
//!
//! The SSH server may fail to start, or stop, while HTTP goes on: its port is
//! busy, its host key cannot be read. The one sign of it used to be a line in
//! the log (card_4d25245b6d34). `rg-ssh` keeps the state here, and `rg-http`,
//! which does not know `rg-ssh`, reports it in `/health` and `/metrics`. A
//! process has one SSH server, so the state is the process's.

use std::future::Future;
use std::sync::{PoisonError, RwLock};

/// What the SSH server of this process does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshState {
    /// Nothing is known of it yet: it is starting, or nobody asked for one.
    Starting,
    /// It accepts connections.
    Listening,
    /// It takes no connections, for this reason. The reason names addresses
    /// and paths: it is for the log, not for whoever asks over HTTP.
    Down(String),
}

static STATE: RwLock<SshState> = RwLock::new(SshState::Starting);

/// What the SSH server does now.
pub fn current() -> SshState {
    STATE.read().unwrap_or_else(PoisonError::into_inner).clone()
}

fn set(state: SshState) {
    *STATE.write().unwrap_or_else(PoisonError::into_inner) = state;
}

/// The SSH server accepts connections from here on.
pub fn listening() {
    set(SshState::Listening);
}

/// The SSH server takes no connections for now, for `reason`.
pub fn down(reason: String) {
    set(SshState::Down(reason));
}

/// Run the SSH server, and record it when it ends any other way than by being
/// asked to.
pub async fn watched(serve: impl Future<Output = anyhow::Result<()>>) -> anyhow::Result<()> {
    /// Dropped with a panicking or aborted server too.
    struct Unfinished(bool);
    impl Drop for Unfinished {
        fn drop(&mut self) {
            if self.0 {
                down("the SSH server was cut short".to_string());
            }
        }
    }

    let mut unfinished = Unfinished(true);
    let result = serve.await;
    unfinished.0 = false;
    if let Err(error) = &result {
        down(format!("{error:#}"));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{current, listening, watched, SshState};

    /// One test, because the state is the process's.
    #[tokio::test]
    async fn the_state_follows_the_server_to_its_end() {
        let stopped = watched(async {
            listening();
            Ok(())
        });
        stopped.await.expect("a server that was asked to stop");
        assert_eq!(current(), SshState::Listening);

        let failed = watched(async { Err(anyhow::anyhow!("in use").context("bind port 22")) });
        assert!(failed.await.is_err());
        assert_eq!(current(), SshState::Down("bind port 22: in use".into()));

        listening();
        let panicked = tokio::spawn(watched(async { panic!("a broken SSH server") }));
        assert!(panicked.await.is_err());
        assert!(matches!(current(), SshState::Down(_)));
    }
}

//! The socket that both hosts listen with.
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tailnet_desk_tailnet::{TailnetError, TailnetTlsListener};
use tokio::{net::TcpStream, time::Instant};

/// So many errors in a row mean that the socket will not work again. A restart of Tailscale
/// can be over before anybody notices it, and the address is the same afterwards.
const LOST_AFTER: u32 = 25;
/// Without an error of its own for so long, the socket works again.
const WORKS_AFTER: Duration = Duration::from_secs(1);
/// The old socket can keep the port until the last handshake on it is over.
const BIND_AGAIN: Duration = Duration::from_secs(2);

/// It has no socket from the moment when that is lost until there is a new one. Sessions go on
/// meanwhile.
pub struct Listening<L> {
    socket: Option<Arc<L>>,
    failures: u32,
    failed: Option<Instant>,
    /// Not before then, after a bind that failed.
    bind_at: Option<Instant>,
}

impl<L> Listening<L> {
    pub fn new(socket: L) -> Self {
        Self {
            socket: Some(Arc::new(socket)),
            failures: 0,
            failed: None,
            bind_at: None,
        }
    }

    pub fn has_socket(&self) -> bool {
        self.socket.is_some()
    }

    /// Whether the new one works is not known yet.
    pub fn renew(&mut self, socket: L, now: Instant) {
        *self = Self::new(socket);
        self.failed = Some(now);
    }

    /// When it is clear that the socket works again, unless it fails until then. Errors about
    /// one connection do not put that off.
    pub fn works_at(&self) -> Option<Instant> {
        let failed = self.failed.filter(|_| self.has_socket());
        failed.map(|at| at + WORKS_AFTER)
    }

    /// Waits for `works_at`. Then call `works`.
    pub async fn seems_to_work(&self) {
        match self.works_at() {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    }

    /// The errors still count. A broken socket can fail as seldom as that.
    pub fn works(&mut self) {
        self.failed = None;
    }

    /// Waits after a bind that failed. The time stays the same if nobody waits meanwhile.
    pub async fn may_bind(&self) {
        if let Some(at) = self.bind_at {
            tokio::time::sleep_until(at).await;
        }
    }

    pub fn not_bound(&mut self, now: Instant) {
        self.bind_at = Some(now + BIND_AGAIN);
    }

    /// The address was gone for a while, and the socket with it.
    pub fn lose(&mut self) {
        self.socket = None;
    }

    /// Call after each accept. An error about one connection says nothing about the listener.
    /// It can come between those of a listener that is broken.
    pub fn accepted(&mut self, error: Option<&TailnetError>, now: Instant) {
        match error {
            None => (self.failures, self.failed) = (0, None),
            Some(TailnetError::Tls(_)) => {
                self.failures += 1;
                self.failed = Some(now);
            }
            Some(_) => {}
        }
        if self.failures >= LOST_AFTER {
            self.socket = None;
        }
    }
}

type Accepted = Result<(TcpStream, SocketAddr, SocketAddr), TailnetError>;

impl Listening<TailnetTlsListener> {
    /// Waits for ever without a socket.
    pub async fn accept(&self) -> (Arc<TailnetTlsListener>, Accepted) {
        match &self.socket {
            Some(socket) => (socket.clone(), socket.accept_tcp().await),
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_socket_is_replaced_and_a_single_failure_is_not() {
        let broken = TailnetError::Tls("no sockets".into());
        let gone = TailnetError::PeerNotVerified("gone".into());
        let now = Instant::now();
        let mut listening = Listening::new(1);
        let fail = |listening: &mut Listening<_>, error, times| {
            for _ in 0..times {
                listening.accepted(Some(error), now);
            }
            listening.has_socket()
        };
        for _ in 0..3 {
            assert!(fail(&mut listening, &broken, 24));
            listening.accepted(None, now);
        }
        assert!(fail(&mut listening, &broken, 24));
        // It comes between them, and neither counts nor ends the row.
        assert!(fail(&mut listening, &gone, 30));
        assert!(!fail(&mut listening, &broken, 1));
        // The new one starts from zero.
        listening.renew(2, now);
        assert_eq!(listening.socket.as_deref(), Some(&2));
        assert!(fail(&mut listening, &broken, 24));
        // Also if the old one was given up for another reason.
        listening.lose();
        assert!(!listening.has_socket());
        listening.renew(3, now);
        assert!(fail(&mut listening, &broken, 24));
        assert!(!fail(&mut listening, &broken, 1));
    }

    #[test]
    fn refused_connections_do_not_put_off_that_the_socket_works_again() {
        let broken = TailnetError::Tls("no sockets".into());
        let refused = TailnetError::PeerNotVerified("this PC".into());
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut listening = Listening::new(());
        assert_eq!(listening.works_at(), None, "nothing was wrong");
        listening.accepted(Some(&refused), at(0));
        assert_eq!(listening.works_at(), None);
        listening.accepted(Some(&broken), at(100));
        listening.accepted(Some(&broken), at(200));
        for ms in [300, 700, 1100] {
            listening.accepted(Some(&refused), at(ms));
            assert_eq!(listening.works_at(), Some(at(1200)));
        }
        listening.accepted(None, at(1150));
        assert_eq!(listening.works_at(), None, "it is known by now");
        // Without a socket nothing works, and a new one has to show it first.
        listening.accepted(Some(&broken), at(2000));
        listening.lose();
        assert_eq!(listening.works_at(), None);
        listening.renew((), at(5000));
        assert_eq!(listening.works_at(), Some(at(6000)));
    }

    #[test]
    fn a_socket_that_fails_now_and_then_is_replaced_too() {
        let broken = TailnetError::Tls("no sockets".into());
        let start = Instant::now();
        let mut listening = Listening::new(());
        for n in 1..=LOST_AFTER {
            assert!(listening.has_socket(), "{n}");
            let now = start + n * 2 * WORKS_AFTER;
            assert_eq!(listening.works_at(), None);
            listening.accepted(Some(&broken), now);
            assert_eq!(listening.works_at().is_some(), n < LOST_AFTER);
            // Nothing for a while, so it is told that it works.
            listening.works();
        }
        assert!(!listening.has_socket());
    }

    #[tokio::test(start_paused = true)]
    async fn the_time_of_the_next_bind_stays_if_something_else_happens() {
        let mut listening = Listening::new(());
        listening.lose();
        let start = Instant::now();
        listening.may_bind().await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        listening.not_bound(start);
        for _ in 0..3 {
            // A client ends.
            let soon = Duration::from_millis(500);
            let wait = tokio::time::timeout(soon, listening.may_bind());
            assert!(wait.await.is_err());
        }
        listening.may_bind().await;
        assert_eq!(start.elapsed().as_secs(), 2);
        // The next one that is lost is replaced at once.
        listening.renew((), Instant::now());
        listening.lose();
        let start = Instant::now();
        listening.may_bind().await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}

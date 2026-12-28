//! Per-connection window references shared by the interactive and service hosts.
//! A request may inspect one foreground window, move it once, and undo once.
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::VecDeque,
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tailnet_desk_input::{WindowMoveError, WindowTarget};
use tailnet_desk_protocol::{
    window_title_char, MonitorInfo, WindowMoveCode as Code, WindowMoveOperation as Op,
    WindowMoveRequest as Request, WindowMoveResult as Reply, WireMessage, MAX_ACTIVE_MONITORS,
    WINDOW_TITLE_LIMIT,
};
use tokio::sync::{mpsc, watch};

const TTL: Duration = Duration::from_secs(30);
const HISTORY: usize = 32;
const MAX_PER_SECOND: usize = 12;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub struct WindowMoves(Ledger<WindowTarget>);

pub struct MoveScope {
    pub epoch: u64,
    /// Both peers support explicit foreground-window source IDs.
    pub foreground: bool,
    pub allowed: bool,
    pub monitors: Vec<MonitorInfo>,
    pub active_ids: Vec<u32>,
}

struct Job {
    request: Arc<Request>,
    scope: MoveScope,
    allowed: Arc<Mutex<dyn Fn() -> bool + Send>>,
    lease: watch::Receiver<()>,
    high_water: u64,
    responses: mpsc::Sender<WireMessage>,
}

/// The reader owns the sender and polls the worker alongside its socket.
/// Neither queued work nor the worker can outlive this session.
pub struct MoveQueue {
    jobs: mpsc::Sender<Job>,
    revoke: watch::Sender<()>,
    pending: Vec<Weak<Request>>,
    high_water: u64,
    active: bool,
}

impl MoveQueue {
    pub fn revoke(&mut self) {
        if self.active {
            // Keep pending receipts: a placement may already have changed the
            // user's window, even if the permission to report it was revoked.
            self.active = false;
            self.revoke.send_replace(());
        }
    }

    /// The reader sends an immediate refusal under its own idle deadlines.
    /// `None` means a new or already pending job owns the reply. Its worker
    /// must keep the real socket queue so it can recheck revocation at send time.
    pub fn submit(
        &mut self,
        request: Request,
        scope: MoveScope,
        responses: &mpsc::Sender<WireMessage>,
        allowed: impl Fn() -> bool + Send + 'static,
    ) -> Result<Option<Reply>, String> {
        let id = request.request_id;
        let reject = |code| Ok(Some(Reply::new(id, code)));
        let status = matches!(request.operation, Op::Status { .. });
        // Carry the prior watermark in wire order. A rejected ID must never
        // execute on retry, nor preempt earlier operations still in the queue.
        let high_water = self.high_water;
        let refusal = if !request.valid() || !scope.allowed {
            self.revoke();
            Some(Code::Forbidden)
        } else if request.epoch != scope.epoch {
            Some(Code::Changed)
        } else {
            None
        };
        if !status || refusal.is_some() {
            self.high_water = high_water.max(id);
        }
        self.pending.retain(|p| p.strong_count() != 0);
        if self.pending.iter().filter_map(Weak::upgrade).any(|p| {
            *p == request
                || (status
                    && p.request_id == id
                    && p.epoch == request.epoch
                    && p.operation.source() == request.operation.source())
        }) {
            // The viewer consumes the first answer for this ID. A probe must
            // never overtake the original, even after permission or epoch loss.
            return Ok(None);
        }
        if let Some(code) = refusal {
            return reject(code);
        }
        let request = Arc::new(request);
        let pending = Arc::downgrade(&request);
        match self.jobs.try_send(Job {
            request,
            scope,
            responses: responses.clone(),
            allowed: Arc::new(Mutex::new(allowed)),
            lease: self.revoke.subscribe(),
            high_water,
        }) {
            Ok(()) => {
                self.active = true;
                self.pending.push(pending);
                Ok(None)
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                reject(if status { Code::Unknown } else { Code::Busy })
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err("Session ended".into()),
        }
    }
}

fn revoked_reply(id: u64, op: &Op, result: &Reply) -> Reply {
    Reply::new(
        id,
        match result.code {
            // A move or undo that already mutated the host window (or became
            // uncertain after SetWindowPos) must not be misreported as
            // Forbidden, yet must strip any post-revocation token.
            Code::Moved | Code::Undone => Code::Unknown,
            Code::Unknown if matches!(op, Op::Move { .. } | Op::Undo { .. }) => Code::Unknown,
            _ => Code::Forbidden,
        },
    )
}

impl WindowMoves {
    /// Drive placements throughout the control session, including while a
    /// packet handler awaits unrelated work. Either side ending drops the other.
    pub async fn with_reader<F: Future<Output = Result<(), String>>>(
        read: impl FnOnce(MoveQueue) -> F,
    ) -> Result<(), String> {
        let (queue, worker) = Self::queue();
        tokio::select! {
            biased;
            result = worker => result,
            result = read(queue) => result,
        }
    }

    pub fn queue() -> (MoveQueue, impl Future<Output = Result<(), String>>) {
        let (jobs, rx) = mpsc::channel(4);
        let (revoke, changes) = watch::channel(());
        let queue = MoveQueue {
            jobs,
            revoke,
            pending: Vec::new(),
            high_water: 0,
            active: false,
        };
        (queue, Self::default().run(rx, changes))
    }

    async fn run(
        mut self,
        mut jobs: mpsc::Receiver<Job>,
        mut changes: watch::Receiver<()>,
    ) -> Result<(), String> {
        loop {
            let job = tokio::select! {
                biased;
                change = changes.changed() => {
                    if change.is_err() { return Ok(()); }
                    self.revoke();
                    continue;
                }
                job = jobs.recv() => {
                    let Some(job) = job else { return Ok(()); };
                    job
                }
                _ = tokio::time::sleep(Duration::from_secs(1)), if !self.0.history.is_empty() || !self.0.targets.is_empty() => {
                    self.expire();
                    continue;
                }
            };
            let Job {
                request,
                scope,
                allowed,
                lease,
                high_water,
                responses,
            } = job;
            self.0.high_water = self.0.high_water.max(high_water);
            let id = request.request_id;
            let revoked = lease.has_changed().unwrap_or(true);
            let permitted = move || {
                // This job's check is Send, not necessarily Sync. Never wait
                // for a placement thread still unwinding after a timeout.
                !lease.has_changed().unwrap_or(true)
                    && allowed.try_lock().is_ok_and(|check| check())
                    && !lease.has_changed().unwrap_or(true)
            };
            let result = if revoked {
                Reply::new(id, Code::Forbidden)
            } else {
                self.process((*request).clone(), scope, permitted.clone())
                    .await
            };
            self.deliver(&request, result, &responses, permitted)
                .await?;
        }
    }

    async fn deliver(
        &mut self,
        request: &Request,
        mut result: Reply,
        responses: &mpsc::Sender<WireMessage>,
        permitted: impl Fn() -> bool,
    ) -> Result<(), String> {
        let slot = responses.reserve().await.map_err(|_| "Session ended")?;
        // A layout or access change need not wake the control reader. Check
        // again after backpressure, before releasing any title or token.
        if !permitted() {
            self.revoke();
            result = revoked_reply(request.request_id, &request.operation, &result);
        }
        slot.send(WireMessage::WindowMoveResult { result });
        Ok(())
    }

    // The worker executes requests in wire order. No session lock is held
    // while Windows checks the foreground window and applies the placement.
    pub async fn process(
        &mut self,
        request: Request,
        scope: MoveScope,
        still_allowed: impl Fn() -> bool + Send + 'static,
    ) -> Reply {
        let id = request.request_id;
        let mut ledger = std::mem::take(&mut self.0);
        let (cancelled, cancel) = tokio::sync::oneshot::channel::<()>();
        let result = tokio::task::spawn_blocking(move || {
            let reply = ledger.handle(request, &scope, Instant::now(), move || {
                !cancelled.is_closed() && still_allowed()
            });
            (ledger, reply)
        })
        .await;
        drop(cancel);
        match result {
            Ok((ledger, reply)) => {
                self.0 = ledger;
                reply
            }
            Err(_) => {
                // An unexpected panic must not allow replay of an older request.
                self.0.high_water = u64::MAX;
                Reply::new(id, Code::Failed)
            }
        }
    }

    pub fn revoke(&mut self) {
        self.0.revoke();
    }

    pub fn expire(&mut self) {
        if !self.0.targets.is_empty() || !self.0.history.is_empty() {
            self.0.expire(Instant::now());
        }
    }
}

trait Target: Sized {
    fn capture(monitors: &[MonitorInfo]) -> Result<(Self, u32), Code>;
    fn title(&self) -> &str;
    fn move_to(
        &mut self,
        monitor: &MonitorInfo,
        allowed: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), Code>;
    fn undo(&mut self, allowed: impl Fn() -> bool + Send + 'static) -> Result<(), Code>;
}

fn convert(error: WindowMoveError) -> Code {
    match error {
        WindowMoveError::NoWindow => Code::NoWindow,
        WindowMoveError::WrongMonitor => Code::WrongMonitor,
        WindowMoveError::Protected => Code::Protected,
        WindowMoveError::Forbidden => Code::Forbidden,
        WindowMoveError::Changed => Code::Changed,
        WindowMoveError::Unavailable => Code::Unavailable,
        WindowMoveError::Failed => Code::Failed,
        WindowMoveError::Unknown => Code::Unknown,
    }
}

impl Target for WindowTarget {
    fn capture(monitors: &[MonitorInfo]) -> Result<(Self, u32), Code> {
        Self::capture(monitors).map_err(convert)
    }
    fn title(&self) -> &str {
        self.title()
    }
    fn move_to(
        &mut self,
        monitor: &MonitorInfo,
        allowed: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), Code> {
        self.move_to(monitor, allowed).map_err(convert)
    }
    fn undo(&mut self, allowed: impl Fn() -> bool + Send + 'static) -> Result<(), Code> {
        self.undo(allowed).map_err(convert)
    }
}

struct Selection<T> {
    target: T,
    token: String,
    // The viewer must still control the stream where it opened the picker.
    // The selected application can be on an entirely different monitor.
    anchor_id: u32,
    source: MonitorInfo,
    moved_to: Option<MonitorInfo>,
    issued: Instant,
}

struct Receipt {
    request: Request,
    reply: Reply,
    at: Instant,
}

struct Ledger<T> {
    epoch: Option<u64>,
    high_water: u64,
    targets: Vec<Selection<T>>,
    history: VecDeque<Receipt>,
    rate: VecDeque<Instant>,
}

impl<T> Default for Ledger<T> {
    fn default() -> Self {
        Self {
            epoch: None,
            high_water: 0,
            targets: vec![],
            history: VecDeque::new(),
            rate: VecDeque::new(),
        }
    }
}

fn token() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    format!("{:032x}", u128::from_be_bytes(bytes))
}

impl<T: Target> Ledger<T> {
    fn revoke(&mut self) {
        self.targets.clear();
        self.history.clear();
        self.epoch = None;
    }

    fn expire(&mut self, now: Instant) {
        self.targets.retain(|s| now.duration_since(s.issued) < TTL);
        self.history.retain(|r| now.duration_since(r.at) < TTL);
    }

    fn handle(
        &mut self,
        request: Request,
        scope: &MoveScope,
        now: Instant,
        still_allowed: impl Fn() -> bool + Send + 'static,
    ) -> Reply {
        let id = request.request_id;
        let source = request.operation.source();
        if self.epoch != Some(scope.epoch) || !scope.allowed {
            self.revoke();
            self.epoch = Some(scope.epoch);
        }
        self.expire(now);
        if !request.valid() || !scope.allowed || !still_allowed() {
            self.revoke();
            self.high_water = self.high_water.max(id);
            return Reply::new(id, Code::Forbidden);
        }
        if request.epoch != scope.epoch {
            self.high_water = self.high_water.max(id);
            return Reply::new(id, Code::Changed);
        }
        let status = matches!(request.operation, Op::Status { .. });
        if let Some(receipt) = self.history.iter().find(|r| r.request.request_id == id) {
            return if receipt.request == request
                || (status && receipt.request.operation.source() == source)
            {
                receipt.reply.clone()
            } else {
                Reply::new(id, Code::Changed)
            };
        }
        if status || id <= self.high_water {
            return Reply::new(id, Code::Unknown);
        }
        self.high_water = id;
        self.rate
            .retain(|at| now.duration_since(*at) < Duration::from_secs(1));
        let reply = if self.rate.len() >= MAX_PER_SECOND {
            Reply::new(id, Code::Busy)
        } else {
            self.rate.push_back(now);
            self.perform(&request, scope, now, still_allowed)
                .unwrap_or_else(|code| Reply::new(id, code))
        };
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(Receipt {
            request,
            reply: reply.clone(),
            at: now,
        });
        reply
    }

    fn perform(
        &mut self,
        request: &Request,
        scope: &MoveScope,
        now: Instant,
        still_allowed: impl Fn() -> bool + Send + 'static,
    ) -> Result<Reply, Code> {
        let id = request.request_id;
        let src = request.operation.source();
        let source = scope
            .monitors
            .iter()
            .find(|m| m.id == src)
            .ok_or(Code::Unavailable)?;
        match &request.operation {
            Op::Inspect { .. } => {
                if !scope.active_ids.contains(&src) {
                    return Err(Code::WrongMonitor);
                }
                if scope.monitors.len() < 2 {
                    return Err(Code::Unavailable);
                }
                // A newer inspection on a screen supersedes its outstanding picker.
                self.targets
                    .retain(|s| s.anchor_id != src || s.moved_to.is_some());
                if self.targets.len() >= MAX_ACTIVE_MONITORS * 2 {
                    return Err(Code::Busy);
                }
                let candidates = if scope.foreground {
                    scope.monitors.as_slice()
                } else {
                    std::slice::from_ref(source)
                };
                let (target, source_id) = T::capture(candidates)?;
                let actual = candidates
                    .iter()
                    .find(|m| m.id == source_id)
                    .ok_or(Code::Unavailable)?;
                if !still_allowed() {
                    self.revoke();
                    return Err(Code::Forbidden);
                }
                let mut reply = Reply::new(id, Code::Ready);
                reply.source_id = scope.foreground.then_some(actual.id);
                reply.title = Some(
                    target
                        .title()
                        .chars()
                        .filter(|ch| window_title_char(*ch))
                        .take(WINDOW_TITLE_LIMIT)
                        .collect(),
                );
                let token = token();
                reply.token = Some(token.clone());
                self.targets.push(Selection {
                    target,
                    token,
                    anchor_id: src,
                    source: actual.clone(),
                    moved_to: None,
                    issued: now,
                });
                Ok(reply)
            }
            Op::Move { token: key, .. } | Op::Undo { token: key, .. } => {
                let pos = self
                    .targets
                    .iter()
                    .position(|s| &s.token == key)
                    .ok_or(Code::Expired)?;
                if &self.targets[pos].source != source {
                    return Err(Code::Changed);
                }
                let mut selection = self.targets.swap_remove(pos);
                let issued = selection.issued;
                let permitted = move || still_allowed() && issued.elapsed() < TTL;
                if let Op::Move { destination_id, .. } = &request.operation {
                    if selection.moved_to.is_some() {
                        return Err(Code::Changed);
                    }
                    if !scope.active_ids.contains(&selection.anchor_id)
                        || (!scope.foreground && selection.anchor_id != src)
                    {
                        return Err(Code::WrongMonitor);
                    }
                    let dest = scope
                        .monitors
                        .iter()
                        .find(|m| m.id == *destination_id)
                        .ok_or(Code::Unavailable)?;
                    if !permitted() {
                        self.revoke();
                        return Err(Code::Forbidden);
                    }
                    selection.target.move_to(dest, permitted)?;
                    selection.moved_to = Some(dest.clone());
                    selection.issued = now;
                    selection.token = token();
                    let mut reply = Reply::new(id, Code::Moved);
                    reply.token = Some(selection.token.clone());
                    // Each viewer only offers its latest undo for a given picker.
                    self.targets
                        .retain(|s| s.anchor_id != selection.anchor_id || s.moved_to.is_none());
                    self.targets.push(selection);
                    Ok(reply)
                } else {
                    let dest = selection.moved_to.as_ref().ok_or(Code::Changed)?;
                    if !scope.monitors.contains(dest) {
                        return Err(Code::Unavailable);
                    }
                    if !permitted() {
                        self.revoke();
                        return Err(Code::Forbidden);
                    }
                    selection.target.undo(permitted)?;
                    Ok(Reply::new(id, Code::Undone))
                }
            }
            Op::Status { .. } => Err(Code::Unknown),
        }
    }
}

use super::*;
#[cfg(feature = "desktop")]
use std::collections::HashSet;
use std::{collections::HashMap, sync::atomic::{AtomicBool, Ordering}, time::Instant};
use tokio::sync::{Semaphore, watch};

#[derive(Default)]
pub(crate) struct Host {
    #[cfg(feature = "desktop")]
    pub(crate) desktops: Mutex<HashMap<usize, (EndpointId, bool)>>,
    pub(crate) connections: Mutex<HashMap<usize, (EndpointId, Connection)>>,
    peers: Arc<Mutex<HashMap<EndpointId, Arc<Peer>>>>,
    outbox: Arc<Mutex<Outbox>>,
    #[cfg(feature = "desktop")]
    pub(crate) pulling: Mutex<HashSet<EndpointId>>,
    #[cfg(feature = "desktop")]
    pub(crate) unacked: Mutex<HashMap<EndpointId, u128>>,
    #[cfg(feature = "desktop")]
    pub(crate) inbox: Mutex<std::collections::VecDeque<(String, String)>>,
    #[cfg(windows)]
    receiving: Arc<()>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Pending {
    id: u128,
    peer: EndpointId,
    #[serde(flatten)]
    body: Body,
    expires: u64,
    #[serde(skip)]
    transient: bool,
    #[serde(skip)]
    volatile: bool,
    #[serde(skip)]
    accepted: Option<usize>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum Body {
    File { path: PathBuf, stamp: platform::Identity },
    Text { text: String },
}

impl Pending {
    fn offer(&self) -> Result<Offer> {
        let id = self.id;
        Ok(match &self.body {
            Body::File { path, stamp } => Offer {
                id, kind: EntryKind::File, name: path.file_name().and_then(|n| n.to_str()).context("invalid file name")?.to_owned(),
                len: stamp.len, modified_ms: stamp.time.duration_since(std::time::UNIX_EPOCH)?.as_millis().try_into()?,
            },
            Body::Text { text } => Offer {
                id, kind: EntryKind::Text, name: text.chars().take(120).collect(), len: text.len() as u64, modified_ms: 0,
            },
        })
    }
}

enum OfferReply {
    Frame(Reply),
    Data(std::fs::File, platform::Identity, u64),
}

#[derive(Default)]
struct Outbox {
    path: PathBuf,
    items: Vec<Pending>,
}

impl Outbox {
    fn load(&mut self, home: &std::path::Path, me: EndpointId) -> Result<()> {
        let path = home.join(format!(".rc-offers-{me}.json"));
        if self.path != path {
            let items = match std::fs::read(&path) {
                Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                    crate::log!("malformed file outbox: {e}");
                    Vec::new()
                }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
                Err(e) => return Err(e.into()),
            };
            *self = Self { path, items };
        }
        self.retain(|_| true, rc_ident::proof::unix_now())
    }

    fn check_user(&mut self, home: &std::path::Path, me: EndpointId) -> Result<()> {
        if self.path.as_os_str().is_empty() { self.load(home, me)?; }
        ensure!(self.path.parent() == Some(home), "console user changed");
        Ok(())
    }

    fn respond(&mut self, peer: EndpointId, transient: bool, session: usize, request: Request) -> Result<OfferReply> {
        let now = rc_ident::proof::unix_now();
        let visible = |p: &Pending| p.peer == peer && p.transient == transient && p.expires > now;
        let claimable = |p: &Pending| visible(p) && p.accepted.is_none_or(|s| s == session);
        let reply = match request {
            Request::Pending => {
                let items = self.items.iter().filter(|p| visible(p) && p.accepted.is_none())
                    .map(Pending::offer).collect::<Result<_>>()?;
                if transient { Reply::Incoming(items) } else { Reply::Pending(items) }
            }
            Request::Ack { id } | Request::Decline { id } => {
                if self.items.iter().any(|p| p.id == id && claimable(p)) { self.remove(peer, id)?; }
                Reply::Done
            }
            Request::GetInit { id, offset } => {
                if let Some(item) = self.items.iter_mut().find(|p| p.id == id && claimable(p))
                    && let Body::Text { text } = &item.body {
                    ensure!(offset == 0, "text cannot be resumed");
                    if transient {
                        item.accepted = Some(session);
                        item.expires = u64::MAX;
                    } else if item.volatile {
                        // The phone acknowledges a preview only on copy/open, possibly after reconnecting.
                        item.expires = now + 86400;
                    }
                    return Ok(OfferReply::Frame(Reply::Text(text.clone())));
                }
                if transient && self.items.iter().any(|p| p.id == id && claimable(p)) {
                    // Thirty seconds to accept this batch, not to finish transferring every byte.
                    for item in self.items.iter_mut().filter(|p| claimable(p)) {
                        item.accepted = Some(session);
                        item.expires = u64::MAX;
                    }
                }
                if self.items.iter().any(|p| p.id == id && claimable(p))
                    && let Some((file, stamp)) = self.source(peer, id, transient)? {
                    return Ok(OfferReply::Data(file, stamp, offset));
                }
                self.retain(|_| true, now)?;
                Reply::Error { code: 410, message: "文件已失效".into() }
            }
            _ => bail!("invalid file offer request"),
        };
        Ok(OfferReply::Frame(reply))
    }

    fn save(&self) -> Result<()> {
        let durable: Vec<_> = self.items.iter().filter(|item| !item.volatile).collect();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        crate::store::write_atomic_with(&self.path, &serde_json::to_vec(&durable)?, &options)
    }

    fn retain(&mut self, keep: impl Fn(&Pending) -> bool, now: u64) -> Result<()> {
        let remove = |item: &Pending| item.expires <= now || !keep(item);
        let mut removed = Vec::new();
        self.items.retain(|item| {
            if !remove(item) { return true; }
            if !item.volatile { removed.push(item.clone()); }
            false
        });
        if !removed.is_empty() && let Err(e) = self.save() {
            self.items.extend(removed);
            return Err(e);
        }
        Ok(())
    }

    #[cfg(feature = "desktop")]
    fn add(&mut self, peer: EndpointId, paths: &[PathBuf], transient: bool) -> Result<()> {
        let entries = paths.iter().map(|path| {
            ensure!(!path.is_dir(), "仅在线电脑支持发送文件夹");
            let (_, stamp) = Dir::source(path).context("待取只支持普通文件")?;
            Ok(Body::File { path: path.clone(), stamp })
        });
        self.insert(peer, entries, transient, transient)
    }

    #[cfg(feature = "desktop")]
    fn insert(&mut self, peer: EndpointId, entries: impl ExactSizeIterator<Item = Result<Body>>,
              transient: bool, volatile: bool) -> Result<()> {
        let count = self.items.iter().filter(|p| p.peer == peer).count();
        ensure!(!transient || count == 0, "请等待对方处理上一批文件");
        ensure!(entries.len() != 0 && count + entries.len() <= MAX_OFFERS, "最多同时待取 128 项");
        let expires = rc_ident::proof::unix_now() + if volatile { 30 } else { 86400 };
        let entries = entries.map(|body| {
            let item = Pending { id: nonce()?, peer, body: body?, expires, transient, volatile, accepted: None };
            item.offer()?;
            Ok(item)
        }).collect::<Result<Vec<_>>>()?;
        let n = self.items.len();
        self.items.extend(entries);
        if !volatile && let Err(e) = self.save() {
            self.items.truncate(n);
            return Err(e);
        }
        Ok(())
    }

    fn clear_offers(&mut self, revoke: impl Fn(EndpointId) -> bool) -> Result<()> {
        self.retain(|p| !revoke(p.peer), rc_ident::proof::unix_now())
    }

    fn remove(&mut self, peer: EndpointId, id: u128) -> Result<()> {
        self.retain(|p| p.peer != peer || p.id != id, rc_ident::proof::unix_now())
    }

    fn source(&mut self, peer: EndpointId, id: u128, trusted: bool) -> Result<Option<(std::fs::File, platform::Identity)>> {
        let Some(item) = self.items.iter().find(|p| p.peer == peer && p.id == id && p.transient == trusted) else {
            return Ok(None);
        };
        if item.expires > rc_ident::proof::unix_now() && let Body::File { path, stamp: expected } = &item.body {
            match Dir::source(path) {
                Ok((file, stamp)) if stamp == *expected => return Ok(Some((file, stamp))),
                Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() != std::io::ErrorKind::NotFound) => return Err(e),
                _ => {}
            }
        }
        self.remove(peer, id)?;
        Ok(None)
    }
}

struct Scope {
    service: bool,
    home: Option<PathBuf>,
    dest: PathBuf,
}

impl Scope {
    fn load(service: bool, configured: Option<&str>, allow_public: bool) -> Result<Self> {
        let result = crate::term_proc::as_file_user(service, |home| {
            let dest = platform::default_dir(home, configured, true)?;
            Ok(Self { service, home: Some(home.to_owned()), dest })
        });
        #[cfg(windows)]
        if service && allow_public && result.as_ref().is_err_and(|e| e.is::<crate::term_proc::NoFileUser>()) {
            let dest = platform::public_download_dir()?;
            return Ok(Self { service, home: None, dest });
        }
        #[cfg(not(windows))]
        let _ = allow_public;
        result
    }

    fn authorized<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        match &self.home {
            Some(expected) => crate::term_proc::as_file_user(self.service, |home| {
                ensure!(home == expected, "console user changed");
                f()
            }),
            None => f(),
        }
    }
}

struct Peer {
    scope: Scope,
    #[cfg(windows)]
    receiving: std::sync::Weak<()>,
    slots: Semaphore,
    revoked: AtomicBool,
    jobs: Mutex<HashMap<u128, (Instant, Arc<Job>)>>,
}

#[derive(Default)]
struct Job {
    transfer: tokio::sync::Mutex<Transfer>,
    cancel: tokio::sync::Notify,
}

#[derive(Default)]
enum Transfer {
    #[default]
    Fresh,
    Put { file: FilePath, len: u64, modified_ms: i64, part: Part },
    Finished { file: FilePath, len: u64, modified_ms: i64, directory: bool, stored: Reply },
}

const KEEP: Duration = Duration::from_secs(120);

#[cfg(feature = "desktop")]
fn direct(own: bool, online: bool, phone: bool) -> Result<bool> {
    ensure!(own || online, "目标设备未在线");
    Ok(online && !phone)
}

impl Host {
    pub(crate) fn has_offers(&self, peer: EndpointId, own: bool) -> bool {
        let now = rc_ident::proof::unix_now();
        self.outbox.lock().unwrap().items.iter().any(|p| p.peer == peer && p.transient != own && p.expires > now && p.accepted.is_none())
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn reload(&self, me: EndpointId, service: bool) -> Result<()> {
        crate::term_proc::as_file_user(service, |home| self.outbox.lock().unwrap().load(home, me))
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn action(
        &self, me: EndpointId, service: bool, cmd: &api::FileCommand, own: bool, online: bool, phone: bool,
    ) -> Result<Option<Vec<api::TransferSnapshot>>> {
        use api::{FileCommand, TransferSnapshot, TransferState};
        let peer = cmd.peer();
        match cmd {
            FileCommand::Send { sources, .. } => {
                ensure!(!sources.is_empty(), "没有可发送的文件");
                if direct(own, online, phone)? { return Ok(None); }
            }
            FileCommand::SendText { text, .. } => {
                validate_text(text)?;
                if direct(own, online, phone)? { return Ok(None); }
            }
            _ => {}
        }
        crate::term_proc::as_file_user(service, |home| {
            let mut queue = self.outbox.lock().unwrap();
            queue.load(home, me)?;
            queue.retain(|p| p.peer != peer || (if p.transient { !own && (online || p.accepted.is_some()) } else { own }), rc_ident::proof::unix_now())?;
            match cmd {
                FileCommand::Send { sources, .. } => queue.add(peer, sources, !own)?,
                FileCommand::SendText { text, .. } => {
                    let entry = Body::Text { text: text.clone() };
                    queue.insert(peer, std::iter::once(Ok(entry)), !own, online)?;
                }
                FileCommand::Cancel { job, .. } => queue.remove(peer, *job)?,
                FileCommand::Refresh { .. } => {}
            }
            let items = queue.items.iter().filter(|p| p.peer == peer).map(|p| {
                let offer = p.offer()?;
                let label = if offer.kind == EntryKind::Text { crate::i18n::tr("文字", "Text").into() } else { offer.name };
                Ok(TransferSnapshot {
                    id: p.id, label, bytes_done: 0, bytes_total: offer.len,
                    state: if p.accepted.is_some() { TransferState::Running } else if p.volatile { TransferState::Queued } else { TransferState::Pending },
                })
            }).collect::<Result<_>>()?;
            Ok(Some(items))
        })
    }

    pub(crate) fn clear_offers(
        &self, me: EndpointId, service: bool, revoke: impl Fn(EndpointId) -> bool,
    ) -> Result<()> {
        crate::term_proc::as_file_user(service, |home| {
            let mut q = self.outbox.lock().unwrap();
            q.load(home, me)?;
            q.clear_offers(revoke)
        })
    }

    pub(crate) fn end_offer_session(&self, session: usize) {
        self.outbox.lock().unwrap().items.retain(|p| p.accepted != Some(session));
    }

    pub(crate) async fn serve_pending(
        &self, conn: &Connection, me: EndpointId, id: EndpointId, service: bool, trusted: bool,
        valid: impl Fn() -> bool,
    ) -> Result<()> {
        loop {
            let (mut out, mut input) = match timeout(IO_WAIT, conn.accept_bi()).await? {
                Ok(stream) => stream,
                Err(_) => return Ok(()),
            };
            let request = Request::decode(read(&mut input).await?)?;
            if !valid() {
                conn.close(crate::net::CLOSE_DENIED.into(), b"file offer revoked");
                return Ok(());
            }
            let offer_id = match &request {
                Request::GetInit { id, .. } => Some(*id),
                _ => None,
            };
            let session = conn.stable_id();
            let queue = self.outbox.clone();
            let rt = tokio::runtime::Handle::current();
            let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
            let mut cancel_tx = Some(cancel_tx);
            let task = tokio::task::spawn_blocking(move || crate::term_proc::as_file_user(service, |home| {
                let result = {
                    let mut q = queue.lock().unwrap();
                    q.check_user(home, me)?;
                    q.respond(id, trusted, session, request)?
                };
                rt.block_on(async {
                    match result {
                        OfferReply::Frame(response) => reply(&mut out, response).await?,
                        OfferReply::Data(mut file, stamp, offset) => {
                            let modified_ms = platform::modified(&file.metadata()?)?;
                            reply(&mut out, Reply::Ready { len: stamp.len, modified_ms, resume_offset: offset }).await?;
                            tokio::select! {
                                biased;
                                _ = cancel_rx => {
                                    let _ = out.reset(crate::net::CLOSE_DISCONNECTED.into());
                                    return Ok(());
                                }
                                res = send_file(&mut out, &mut file, &stamp, offset, |_| {}) => {
                                    res?;
                                }
                            }
                        }
                    }
                    out.finish()?;
                    Ok(())
                })
            }));
            tokio::pin!(task);
            loop {
                tokio::select! {
                    result = &mut task => { result??; break; }
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {
                        if !valid() {
                            if let Some(tx) = cancel_tx.take() { let _ = tx.send(()); }
                            conn.close(crate::net::CLOSE_DENIED.into(), b"file offer revoked");
                            return Ok(());
                        }
                        if offer_id.is_some_and(|oid| !self.outbox.lock().unwrap().items.iter().any(|p| p.id == oid && p.peer == id)) {
                            if let Some(tx) = cancel_tx.take() { let _ = tx.send(()); }
                        }
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    pub(crate) fn receiving(&self) -> bool {
        // Only the host and in-flight uploads hold strong references.
        Arc::strong_count(&self.receiving) > 1
    }

    pub(crate) fn disconnect(&self, peer: Option<EndpointId>) {
        for (device, conn) in self.connections.lock().unwrap().values() {
            if peer.is_none_or(|id| id == *device) {
                conn.close(crate::net::CLOSE_STOPPED.into(), b"file transfer stopped");
            }
        }
        self.peers.lock().unwrap().retain(|id, state| {
            if peer.is_some_and(|p| p != *id) { return true; }
            state.cancel_all();
            false
        });
    }

    pub(crate) async fn serve(
        &self, conn: &Connection, id: EndpointId, service: bool, configured: Option<String>,
        // None denies access; Some records whether a locked/public destination is allowed.
        access: impl AsyncFn() -> Option<bool> + Send + Sync + 'static,
    ) -> Result<()> {
        let allow_public = access().await.context("file permission changed")?;
        let scope = tokio::task::spawn_blocking(move || Scope::load(service, configured.as_deref(), allow_public)).await??;
        let peer = {
            let mut peers = self.peers.lock().unwrap();
            ensure!(peers.len() < 16 || peers.contains_key(&id), "too many file sessions");
            if let Some(state) = peers.get(&id) && (state.scope.home != scope.home || state.scope.dest != scope.dest) {
                state.cancel_all();
                peers.remove(&id);
            }
            let state = peers.entry(id).or_insert_with(|| Arc::new(Peer {
                scope,
                #[cfg(windows)]
                receiving: Arc::downgrade(&self.receiving),
                slots: Semaphore::new(2), revoked: AtomicBool::new(false), jobs: Mutex::default(),
            }));
            state.clone()
        };
        let valid = {
            let conn = conn.clone();
            let peer = peer.clone();
            Arc::new(async move || {
                if access().await.is_some_and(|public| public || peer.scope.home.is_some())
                    && !peer.revoked.load(Ordering::Acquire) { return true; }
                conn.close(crate::net::CLOSE_DENIED.into(), b"file access revoked");
                peer.cancel_all();
                false
            })
        };
        let (stop, _) = watch::channel(false);
        let streams = Arc::new(Semaphore::new(8));
        let mut tick = tokio::time::interval(Duration::from_millis(300));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if !valid().await { break; }
                    peer.prune();
                }
                stream = conn.accept_bi() => {
                    let Ok((mut out, mut input)) = stream else { break };
                    if !valid().await { break; }
                    let Ok(slot) = streams.clone().try_acquire_owned() else {
                        let busy = Reply::Error { code: 429, message: "too many file streams".into() };
                        if let Err(e) = timeout(Duration::from_millis(250), reply(&mut out, busy))
                            .await.context("busy reply timed out").and_then(|r| r).and_then(|_| out.finish().map_err(Into::into))
                        {
                            crate::log!("file stream limit for {}: {e:#}", id.fmt_short());
                        }
                        continue;
                    };
                    let mut stopped = stop.subscribe();
                    let state = peer.clone();
                    let valid = valid.clone();
                    let rt = tokio::runtime::Handle::current();
                    tokio::task::spawn_blocking(move || {
                        let _slot = slot;
                        let outcome = state.scope.authorized(|| rt.block_on(async {
                            tokio::select! {
                                biased;
                                _ = stopped.changed() => bail!("file access ended"),
                                result = state.process(&mut out, &mut input, &*valid) => result,
                            }
                        }));
                        if let Err(err) = outcome {
                            let code = match err.downcast_ref::<std::io::Error>().map(|e| e.kind()) {
                                Some(std::io::ErrorKind::PermissionDenied) => 403,
                                Some(std::io::ErrorKind::NotFound) => 404,
                                Some(std::io::ErrorKind::StorageFull) => 507,
                                _ => 500,
                            };
                            let _ = rt.block_on(reply(&mut out, Reply::Error { code, message: err.to_string() }));
                        }
                        let _ = out.finish();
                    });
                }
            }
        }
        stop.send_replace(true);
        if peer.revoked.load(Ordering::Acquire) {
            self.peers.lock().unwrap().retain(|_, state| !Arc::ptr_eq(state, &peer));
        } else {
            let weak = Arc::downgrade(&peer);
            let peers = self.peers.clone();
            tokio::spawn(async move {
                tokio::time::sleep(KEEP).await;
                let mut peers = peers.lock().unwrap();
                if let Some(state) = peers.get(&id)
                    && std::sync::Weak::ptr_eq(&Arc::downgrade(state), &weak) && Arc::strong_count(state) == 1 {
                    peers.remove(&id);
                }
            });
        }
        Ok(())
    }
}

impl Peer {
    fn prune(&self) {
        self.jobs.lock().unwrap().retain(|_, (time, job)| {
            if Arc::strong_count(job) > 1 { *time = Instant::now(); }
            time.elapsed() < KEEP
        });
    }

    fn cancel_all(&self) {
        self.revoked.store(true, Ordering::Release);
        for (_, (_, job)) in self.jobs.lock().unwrap().drain() { job.cancel.notify_one(); }
    }

    async fn process(&self, out: &mut SendStream, input: &mut RecvStream, valid: &impl AsyncFn() -> bool) -> Result<()> {
        let request = Request::decode(read(input).await?)?;
        ensure!(!self.revoked.load(Ordering::Acquire), "file access revoked");
        if self.scope.home.is_none() && !matches!(&request,
            Request::PutInit { file, kind: EntryKind::File, .. } if !file.relative.contains('/'))
            && !matches!(request, Request::Cancel { .. }) {
            return reply(out, Reply::Error { code: 403, message: "only individual files can be received when no console user is signed in".into() }).await;
        }
        let response = match request {
            Request::Cancel { id } => {
                if let Some((_, job)) = self.jobs.lock().unwrap().remove(&id) { job.cancel.notify_one(); }
                Reply::Done
            }
            Request::PutInit { id, .. } => {
                let job = {
                    let mut jobs = self.jobs.lock().unwrap();
                    if jobs.len() >= 64 && !jobs.contains_key(&id) {
                        let key = jobs.iter().filter(|(_, (_, j))| Arc::strong_count(j) == 1)
                            .min_by_key(|(_, (t, _))| t).context("too many active transfers")?.0.to_owned();
                        jobs.remove(&key);
                    }
                    let entry = jobs.entry(id).or_insert_with(|| (Instant::now(), Arc::new(Job::default())));
                    entry.0 = Instant::now();
                    entry.1.clone()
                };
                let mut state = timeout(Duration::from_secs(5), job.transfer.lock()).await.context("transfer already active")?;
                tokio::select! {
                    biased;
                    _ = job.cancel.notified() => Reply::Error { code: 499, message: "transfer cancelled".into() },
                    result = async {
                        let _permit = timeout(IO_WAIT, self.slots.acquire()).await??;
                        self.transfer(&mut state, request, out, input, valid).await
                    } => result?,
                }
            }
            _ => bail!("invalid upload request"),
        };
        reply(out, response).await
    }

    async fn transfer(&self, state: &mut Transfer, request: Request, out: &mut SendStream,
                      input: &mut RecvStream, valid: &impl AsyncFn() -> bool) -> Result<Reply> {
        match request {
            Request::PutInit { mut file, len, modified_ms, kind, .. } => {
                let directory = kind == EntryKind::Directory;
                ensure!(!file.relative.is_empty(), "missing destination name");
                let path = platform::resolve(&self.scope.dest, &file.relative)?;
                if let Transfer::Finished { file: previous, len: old, modified_ms: time, directory: was_dir, stored } = state {
                    ensure!(*previous == file && *old == len && *time == modified_ms && *was_dir == directory, "transfer id reused");
                    reply(out, Reply::Ready { len, modified_ms, resume_offset: len }).await?;
                    receive_file(input, None, len, len, |_| {}).await?;
                    return Ok(stored.clone());
                }
                let requested = file.clone();
                if directory {
                    ensure!(matches!(state, Transfer::Fresh), "transfer id reused");
                    reply(out, Reply::Ready { len, modified_ms, resume_offset: 0 }).await?;
                    receive_file(input, None, 0, 0, |_| {}).await?;
                    ensure!(valid().await, "file access revoked");
                    Dir::open(&path, true)?;
                } else {
                    if matches!(state, Transfer::Fresh) {
                        *state = Transfer::Put { file: file.clone(), len, modified_ms, part: Part::create(&path, len)? };
                    }
                    let Transfer::Put { file: old, len: old_len, modified_ms: old_time, part } = state else { bail!("transfer id reused") };
                    if *old != file || *old_len != len || *old_time != modified_ms {
                        *state = Transfer::Fresh;
                        return Ok(Reply::Error { code: 412, message: "upload source changed".into() });
                    }
                    #[cfg(windows)]
                    let _receiving = self.receiving.upgrade();
                    let offset = part.file.metadata()?.len();
                    reply(out, Reply::Ready { len, modified_ms, resume_offset: offset }).await?;
                    receive_file(input, Some(part), len, offset, |_| {}).await?;
                    part.sync(len)?;
                    ensure!(valid().await, "file access revoked");
                    let saved = part.publish()?;
                    let name = saved.file_name().unwrap().to_str().unwrap();
                    file.relative = match file.relative.rsplit_once('/') {
                        Some((parent, _)) => format!("{parent}/{name}"),
                        None => name.to_owned(),
                    };
                }
                let stored = Reply::Stored { file };
                *state = Transfer::Finished { file: requested, len, modified_ms, directory, stored: stored.clone() };
                Ok(stored)
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(all(test, feature = "desktop"))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn delivery_is_offline_only_for_own_and_consent_only_for_live_guests() {
        for phone in [false, true] {
            assert!(direct(false, false, phone).is_err());
            assert!(!direct(true, false, phone).unwrap());
            assert_eq!(direct(true, true, phone).unwrap(), !phone);
            assert_eq!(direct(false, true, phone).unwrap(), !phone);
        }
    }

    #[test]
    fn text_offers_only_persist_offline_and_clear_on_cancel_or_expiry() -> Result<()> {
        let root = std::env::temp_dir().join(format!("rc-text-{:032x}", nonce()?));
        fs::create_dir(&root)?;
        let me = iroh::SecretKey::generate().public();
        let peer = iroh::SecretKey::generate().public();
        let entry = |text: &str| std::iter::once(Ok(Body::Text { text: text.into() }));
        let mut q = Outbox::default();
        q.load(&root, me)?;
        q.insert(peer, entry("online"), false, true)?;
        assert!(!q.path.exists());
        let online = q.items[0].id;
        let now = rc_ident::proof::unix_now();
        q.respond(peer, false, 1, Request::GetInit { id: online, offset: 0 })?;
        assert!(q.items[0].expires >= now + 86400);
        let link = "https://example.test/中文";
        q.insert(peer, entry(link), false, false)?;
        q.insert(peer, entry("expire"), false, false)?;
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&q.path)?.permissions()) & 0o777, 0o600);
        let mut reloaded = Outbox::default();
        reloaded.load(&root, me)?;
        assert_eq!(reloaded.items.len(), 2);
        let id = reloaded.items[0].id;
        assert!(reloaded.respond(peer, false, 0, Request::GetInit { id, offset: 1 }).is_err());
        assert!(matches!(reloaded.respond(peer, false, 0, Request::GetInit { id, offset: 0 })?,
                         OfferReply::Frame(Reply::Text(text)) if text == link));
        reloaded.remove(peer, id)?;
        let deadline = reloaded.items[0].expires;
        assert!((now+86400..=rc_ident::proof::unix_now()+86400).contains(&deadline));
        reloaded.retain(|_| true, deadline)?;
        assert_eq!(fs::read(&reloaded.path)?, b"[]");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn references_are_scoped_expire_and_never_delete_sources() -> Result<()> {
        let root = std::env::temp_dir().join(format!("rc-queue-{:032x}", nonce()?));
        fs::create_dir(&root)?;
        #[cfg(unix)]
        let root = root.canonicalize()?;
        let me = iroh::SecretKey::generate().public();
        let peer = iroh::SecretKey::generate().public();
        let source = root.join("offer.bin");
        fs::write(&source, b"actual source")?;
        let mut q = Outbox::default();
        q.load(&root, me)?;
        let paths = std::slice::from_ref(&source);
        let before = rc_ident::proof::unix_now();
        q.add(peer, paths, false)?;
        q.add(me, paths, true)?;
        let mut reloaded = Outbox::default();
        reloaded.load(&root, me)?;
        assert_eq!(reloaded.items.len(), 1);
        let id = reloaded.items[0].id;
        assert!(reloaded.source(me, id, false)?.is_none());
        assert!(reloaded.source(peer, id, true)?.is_none());
        assert!(reloaded.source(peer, id, false)?.is_some());
        let deadline = reloaded.items[0].expires;
        assert!((before+86400..=rc_ident::proof::unix_now()+86400).contains(&deadline));
        reloaded.retain(|_| true, deadline)?;
        assert!(reloaded.items.is_empty());
        reloaded.add(peer, paths, false)?;
        reloaded.remove(peer, reloaded.items[0].id)?;
        assert_eq!(fs::read(&source)?, b"actual source");
        reloaded.add(peer, paths, false)?;
        fs::write(&source, b"changed")?;
        assert!(reloaded.source(peer, reloaded.items[0].id, false)?.is_none());
        assert!(reloaded.items.is_empty());
        reloaded.add(peer, paths, false)?;
        fs::remove_file(&source)?;
        assert!(reloaded.source(peer, reloaded.items[0].id, false)?.is_none());
        assert_eq!(fs::read(&reloaded.path)?, b"[]");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn file_requests_load_cold_outbox_and_prune_invalid_sources() -> Result<()> {
        let root = std::env::temp_dir().join(format!("rc-cold-outbox-{:032x}", nonce()?));
        fs::create_dir(&root)?;
        #[cfg(unix)]
        let root = root.canonicalize()?;
        let me = iroh::SecretKey::generate().public();
        let peer = iroh::SecretKey::generate().public();
        let changed = root.join("changed.txt");
        let removed = root.join("removed.txt");
        fs::write(&changed, b"old")?;
        fs::write(&removed, b"old")?;
        let mut seed = Outbox::default();
        seed.load(&root, me)?;
        seed.add(peer, &[changed.clone(), removed.clone()], false)?;
        let mut cold = Outbox::default();
        cold.check_user(&root, me)?;
        assert!(cold.check_user(&root.join("other"), me).is_err());
        let OfferReply::Frame(Reply::Pending(items)) = cold.respond(peer, false, 1, Request::Pending)? else {
            panic!("expected pending offers");
        };
        assert_eq!(items.len(), 2);
        fs::write(&changed, b"replacement")?;
        fs::remove_file(&removed)?;
        for item in items {
            assert!(matches!(
                cold.respond(peer, false, 1, Request::GetInit { id: item.id, offset: 0 })?,
                OfferReply::Frame(Reply::Error { code: 410, .. })
            ));
        }
        assert!(cold.items.is_empty());
        assert_eq!(fs::read(&cold.path)?, b"[]");
        assert_eq!(fs::read(&changed)?, b"replacement");
        fs::write(&cold.path, b"not a json file")?;
        let mut damaged = Outbox::default();
        damaged.check_user(&root, me)?;
        assert_eq!(damaged.path, cold.path);
        assert!(damaged.items.is_empty());
        damaged.add(peer, &[changed], false)?;
        let mut reloaded = Outbox::default();
        reloaded.check_user(&root, me)?;
        assert_eq!(reloaded.items.len(), 1);
        let other = iroh::SecretKey::generate().public();
        reloaded.add(other, &[root.join("changed.txt")], false)?;
        reloaded.clear_offers(|id| id == peer)?;
        let mut reopened = Outbox::default();
        reopened.check_user(&root, me)?;
        assert_eq!(reopened.items.len(), 1);
        assert_eq!(reopened.items[0].peer, other);
        assert_eq!(fs::read(root.join("changed.txt"))?, b"replacement");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn file_transient_decline_expiry_and_disconnect_are_scoped() -> Result<()> {
        let root = std::env::temp_dir().join(format!("rc-transient-{:032x}", nonce()?));
        fs::create_dir(&root)?;
        #[cfg(unix)]
        let root = root.canonicalize()?;
        let me = iroh::SecretKey::generate().public();
        let peer = iroh::SecretKey::generate().public();
        let path = root.join("offer.txt");
        fs::write(&path, b"temporary")?;
        let mut q = Outbox::default();
        q.load(&root, me)?;
        let paths = std::slice::from_ref(&path);
        let before = rc_ident::proof::unix_now();
        q.add(peer, paths, true)?;
        assert!((before + 30..=rc_ident::proof::unix_now() + 30).contains(&q.items[0].expires));
        let id = q.items[0].id;
        assert!(matches!(q.respond(peer, true, 1, Request::Decline { id })?, OfferReply::Frame(Reply::Done)));
        assert!(q.items.is_empty());
        q.add(peer, paths, true)?;
        let id = q.items[0].id;
        q.items[0].expires = rc_ident::proof::unix_now();
        assert!(matches!(q.respond(peer, true, 1, Request::GetInit { id, offset: 0 })?,
            OfferReply::Frame(Reply::Error { code: 410, .. })));
        assert!(q.items.is_empty());
        q.add(peer, paths, true)?;
        let id = q.items[0].id;
        assert!(matches!(q.respond(peer, true, 1, Request::GetInit { id, offset: 0 })?,
            OfferReply::Data(..)));
        assert!(matches!(q.respond(peer, true, 2, Request::GetInit { id, offset: 0 })?,
            OfferReply::Frame(Reply::Error { code: 410, .. })));
        let host = Host { outbox: Arc::new(Mutex::new(q)), ..Host::default() };
        host.end_offer_session(2);
        assert_eq!(host.outbox.lock().unwrap().items.len(), 1);
        host.end_offer_session(1);
        assert!(host.outbox.lock().unwrap().items.is_empty());
        assert_eq!(fs::read(&path)?, b"temporary");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn stop_files_closes_with_terminal_code() -> Result<()> {
        use iroh::{Endpoint, RelayMode, endpoint::{presets::Minimal, ConnectionError}};
        let bind = || Endpoint::builder(Minimal).alpns(vec![FILES_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled).bind_addr("127.0.0.1:0").unwrap().bind();
        let (a, b) = tokio::try_join!(bind(), bind())?;
        let addr = b.bound_sockets().into_iter().find(|a| a.is_ipv4() && a.ip().is_loopback()).unwrap();
        let (client, server) = tokio::join!(
            a.connect(crate::net::dial_addr(b.id(), &[addr], &[]), FILES_ALPN),
            async { b.accept().await.unwrap().await.unwrap() },
        );
        let host = Host::default();
        host.connections.lock().unwrap().insert(server.stable_id(), (a.id(), server));
        host.disconnect(None);
        assert!(matches!(timeout(Duration::from_secs(5), client?.closed()).await?,
            ConnectionError::ApplicationClosed(c) if c.error_code.into_inner() == u64::from(crate::net::CLOSE_STOPPED)));
        Ok(())
    }

    #[tokio::test]
    async fn pending_ack_follows_durable_save_and_clears_the_offer() -> Result<()> {
        use iroh::{Endpoint, RelayMode, endpoint::presets::Minimal};
        let root = std::env::temp_dir().join(format!("rc-inbox-{:032x}", nonce()?));
        fs::create_dir(&root)?;
        #[cfg(unix)]
        let root = root.canonicalize()?;
        let dest = root.join("dest");
        fs::create_dir(&dest)?;
        let path = root.join("sample.txt");
        fs::write(&path, b"queue")?;
        let bind = || Endpoint::builder(Minimal).alpns(vec![FILES_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled).bind_addr("127.0.0.1:0").unwrap().bind();
        let (a, b) = tokio::try_join!(bind(), bind())?;
        let mut q = Outbox::default();
        q.load(&root, b.id())?;
        q.add(a.id(), std::slice::from_ref(&path), false)?;
        let offer = q.items[0].offer()?;
        let addr = b.bound_sockets().into_iter().find(|a| a.is_ipv4() && a.ip().is_loopback()).unwrap();
        let unacked = Mutex::default();
        for lose_ack in [true, false] {
            let (client, server) = tokio::join!(
                a.connect(crate::net::dial_addr(b.id(), &[addr], &[]), FILES_ALPN),
                async { b.accept().await.unwrap().await.unwrap() },
            );
            let conn = client?;
            let sender = async {
                let mut requests = vec![Request::Pending];
                if lose_ack { requests.push(Request::GetInit { id: offer.id, offset: 0 }); }
                requests.push(Request::Ack { id: offer.id });
                for request in requests {
                    let (mut tx, mut rx) = server.accept_bi().await?;
                    assert_eq!(Request::decode(read(&mut rx).await?)?, request);
                    match request {
                        Request::Pending => reply(&mut tx, Reply::Pending(vec![offer.clone()])).await?,
                        Request::GetInit { id, .. } => {
                            let (mut file, stamp) = q.source(server.remote_id(), id, false)?.unwrap();
                            reply(&mut tx, Reply::Ready { len: stamp.len, modified_ms: offer.modified_ms, resume_offset: 0 }).await?;
                            send_file(&mut tx, &mut file, &stamp, 0, |_| {}).await?;
                        }
                        Request::Ack { id } => {
                            assert_eq!(fs::read(dest.join("sample.txt"))?, b"queue");
                            if lose_ack {
                                server.close(crate::net::CLOSE_DISCONNECTED.into(), b"lost receipt");
                                return Ok(());
                            }
                            q.remove(server.remote_id(), id)?;
                            reply(&mut tx, Reply::Done).await?;
                        }
                        _ => unreachable!(),
                    }
                    tx.finish()?;
                }
                Ok::<_, anyhow::Error>(())
            };
            let receiver = client::collect(&conn, &unacked, || Ok(dest.clone()), async || true, async || false, |_| unreachable!());
            let (sent, received) = timeout(Duration::from_secs(10), async { tokio::join!(sender, receiver) }).await?;
            sent?;
            if lose_ack {
                assert!(received.is_err());
                assert_eq!(unacked.lock().unwrap().get(&b.id()), Some(&offer.id));
            } else {
                received?;
                assert!(unacked.lock().unwrap().is_empty());
            }
        }
        assert_eq!(fs::read_dir(&dest)?.count(), 1);
        assert_eq!(fs::read(&q.path)?, b"[]");
        assert_eq!(fs::read(&path)?, b"queue");
        fs::remove_dir_all(root)?;
        Ok(())
    }
}

//! One image, one recipient, read only. There is no discovery, remote path
//! parameter, relay, shell, or write request. Explicit local start and approval.
//! TLS 1.3 with an ephemeral per-session trust anchor from the invitation.
use crate::{
    flow::*,
    media::{Media, Source, Stamp},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream},
    os::windows::fs::OpenOptionsExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;
const DOMAIN: &str = "image.strata.invalid";
const REQUEST: &[u8; 8] = b"STRGET01";
const RESPONSE: &[u8; 8] = b"STRNET01";
const CHUNK: usize = 1 << 20;
const TTL: Duration = Duration::from_secs(120);
const CONFIRM: Duration = Duration::from_secs(75);
const IO_LIMIT: Duration = Duration::from_secs(20);
type Server = StreamOwned<ServerConnection, TcpStream>;
type Client = StreamOwned<ClientConnection, TcpStream>;

#[derive(Clone, Debug)]
pub enum State {
    Listening,
    Pending(SocketAddr),
    Reading(SocketAddr),
    Ended(&'static str),
}
struct Signal {
    state: Mutex<State>,
    answer: AtomicU8,
    stop: AtomicBool,
    bytes: AtomicU64,
    socket: Mutex<Option<TcpStream>>,
}
impl Signal {
    fn set(&self, s: State) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = s;
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
    fn stop_now(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(s) = self
            .socket
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}
pub struct Host {
    signals: Arc<Signal>,
    invitation: Zeroizing<String>,
    pub addr: SocketAddr,
    pub name: String,
    pub len: u64,
    created: Instant,
}
impl Drop for Host {
    fn drop(&mut self) {
        self.signals.stop_now();
    }
}
fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback() || v.is_private(),
        IpAddr::V6(v) => v.is_loopback() || v.is_unique_local(),
    }
}
// This portable Windows GNU build uses rustls's documented ring provider.
// It offers conventional TLS 1.3 and does not advertise post-quantum groups.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}
fn lock_input(st: &Stamp) -> Result<File> {
    let hold = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&st.path)
        .context("镜像正在写入，请使用静态副本")?;
    st.open()?;
    Ok(hold)
}
impl Host {
    pub fn state(&self) -> State {
        self.signals
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub fn invite(&self) -> Option<&str> {
        if matches!(self.state(), State::Listening) && self.created.elapsed() < TTL {
            Some(&self.invitation)
        } else {
            None
        }
    }
    pub fn remaining(&self) -> u64 {
        TTL.saturating_sub(self.created.elapsed()).as_secs()
    }
    pub fn sent(&self) -> u64 {
        self.signals.bytes.load(Ordering::Relaxed)
    }
    pub fn decide(&self, allow: bool) {
        if matches!(self.state(), State::Pending(_)) {
            let _ = self.signals.answer.compare_exchange(
                0,
                if allow { 1 } else { 2 },
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
    }
    pub fn stop(&self) {
        self.signals.stop_now();
    }
    pub fn create(d: &Media, addr: &str, m: &Meter) -> Result<Self> {
        m.check()?;
        let bind = addr
            .trim()
            .parse::<SocketAddr>()
            .context("需要局域网地址和端口，如 192.168.1.5:0")?;
        ensure!(
            private(bind.ip()),
            "仅支持明确的私有网络地址或本机回环，禁止通配与公网地址"
        );
        ensure!(
            bind.port() == 0 || bind.port() >= 1024,
            "请使用 0 自动选择端口，或指定 1024 以上的端口"
        );
        let mut locks = Vec::new();
        match &d.source {
            Source::Image { file, .. } => locks.push(lock_input(file)?),
            Source::Archive { file, base } => {
                locks.push(lock_input(file)?);
                if let Some(st) = base {
                    locks.push(lock_input(st)?)
                }
            }
            _ => bail!("请先打开独立镜像或 SDI 备份。实盘、远程来源和组合卷需先导出。"),
        };
        let mut input = d.source.open(m)?;
        ensure!(input.seek(SeekFrom::End(0))? == d.len, "镜像容量已变化");
        let key = rcgen::generate_simple_self_signed(vec![DOMAIN.to_owned()])?;
        let cert = key.cert.der().clone();
        let private_key = PrivatePkcs8KeyDer::from(key.signing_key.serialize_der());
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], private_key.into())?;
        config.send_tls13_tickets = 0;
        let listener = TcpListener::bind(bind).context("监听失败，请检查本机地址与端口")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let mut token = Zeroizing::new([0u8; 32]);
        getrandom::fill(token.as_mut()).map_err(|_| anyhow::anyhow!("初始化会话失败"))?;
        let mut invitation =
            Zeroizing::new(format!("strata1|{addr}|{}|", B64.encode(cert.as_ref())));
        B64.encode_string(token.as_ref(), &mut invitation);
        let signals = Arc::new(Signal {
            state: Mutex::new(State::Listening),
            answer: AtomicU8::new(0),
            stop: AtomicBool::new(false),
            bytes: AtomicU64::new(0),
            socket: Mutex::new(None),
        });
        let host = Host {
            signals: signals.clone(),
            invitation,
            addr,
            name: d.name.clone(),
            len: d.len,
            created: Instant::now(),
        };
        let info = (d.len, d.sector);
        m.check()?;
        thread::Builder::new()
            .name("strata-image-share".into())
            .spawn(move || {
                let _locks = locks;
                let status = serve(
                    listener,
                    Arc::new(config),
                    &token,
                    &signals,
                    &mut input,
                    info,
                )
                .unwrap_or("连接已断开或请求无效");
                signals.stop_now();
                signals.set(State::Ended(status));
            })?;
        Ok(host)
    }
}

fn authenticate(socket: TcpStream, config: Arc<ServerConfig>, token: &[u8; 32]) -> Result<Server> {
    socket.set_nonblocking(false)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(Duration::from_secs(6)))?;
    socket.set_write_timeout(Some(Duration::from_secs(6)))?;
    let mut stream = StreamOwned::new(ServerConnection::new(config)?, socket);
    let mut login = Zeroizing::new([0u8; 40]);
    stream.read_exact(login.as_mut())?;
    ensure!(
        &login[..8] == REQUEST && bool::from(token[..].ct_eq(&login[8..])),
        "邀请无效"
    );
    stream
        .sock
        .set_read_timeout(Some(Duration::from_millis(300)))?;
    stream.sock.set_write_timeout(Some(IO_LIMIT))?;
    Ok(stream)
}
fn serve(
    listener: TcpListener,
    config: Arc<ServerConfig>,
    token: &[u8; 32],
    signals: &Signal,
    input: &mut Reader,
    info: (u64, u32),
) -> Result<&'static str> {
    let start = Instant::now();
    let mut attempts = 0;
    let (mut wire, peer) = loop {
        if signals.stopped() {
            return Ok("已停止共享");
        }
        if start.elapsed() >= TTL {
            return Ok("邀请已过期");
        }
        let (socket, addr) = match listener.accept() {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(70));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if !private(addr.ip()) {
            continue;
        }
        *signals.socket.lock().unwrap_or_else(|p| p.into_inner()) = Some(socket.try_clone()?);
        if signals.stopped() {
            return Ok("已停止共享");
        }
        match authenticate(socket, config.clone(), token) {
            Ok(wire) => break (wire, addr),
            Err(_) => {
                signals
                    .socket
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take();
                attempts += 1;
                if attempts >= 4 {
                    return Ok("邀请验证未通过，已停止等待");
                }
            }
        }
    };
    drop(listener);
    if start.elapsed() >= TTL {
        return Ok("邀请已过期");
    }
    signals.set(State::Pending(peer));
    let until = Instant::now() + CONFIRM;
    loop {
        if signals.stopped() {
            return Ok("已停止共享");
        }
        if Instant::now() >= until {
            return Ok("确认超时，未共享任何磁盘内容");
        }
        match signals.answer.load(Ordering::Acquire) {
            1 => break,
            2 => return Ok("已拒绝连接"),
            _ => thread::sleep(Duration::from_millis(60)),
        }
    }
    if signals.stopped() {
        return Ok("已停止共享");
    }
    signals.set(State::Reading(peer));
    let (len, sector) = info;
    wire.write_all(RESPONSE)?;
    wire.write_all(&len.to_le_bytes())?;
    wire.write_all(&sector.to_le_bytes())?;
    wire.flush()?;
    let mut block = vec![0u8; CHUNK];
    while !signals.stopped() {
        let mut req = [0; 13];
        // Windows may leave a blocking receive pending after shutdown on a
        // duplicated socket. Poll with a short timeout and retain partial TLS
        // frames. No application traffic is sent while the peer is idle.
        let deadline = Instant::now() + Duration::from_secs(900);
        let mut used = 0;
        while used < req.len() {
            if signals.stopped() {
                return Ok("已停止共享");
            }
            if Instant::now() >= deadline {
                return Ok("会话空闲超时");
            }
            match wire.read(&mut req[used..]) {
                Ok(0) => return Ok("共享连接已关闭"),
                Ok(n) => used += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return Ok("共享连接已关闭"),
            }
        }
        ensure!(req[0] == b'R', "仅接受读取请求");
        let off = u64::from_le_bytes(req[1..9].try_into()?);
        let n = u32::from_le_bytes(req[9..13].try_into()?) as usize;
        ensure!(
            n > 0 && n <= CHUNK && off.checked_add(n as u64).is_some_and(|end| end <= len),
            "读取越界"
        );
        if signals.stopped() {
            break;
        }
        input.seek(SeekFrom::Start(off))?;
        input.read_exact(&mut block[..n])?;
        if signals.stopped() {
            break;
        }
        wire.write_all(&block[..n])?;
        wire.flush()?;
        signals.bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    Ok("已停止共享")
}

struct Wire {
    tls: Client,
    cache: VecDeque<(u64, Vec<u8>)>,
}
pub struct Remote {
    pub addr: SocketAddr,
    pub len: u64,
    pub sector: u32,
    pub id: uuid::Uuid,
    wire: Mutex<Option<Wire>>,
}
impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadOnlyRemote")
            .field("session", &self.id)
            .field("length", &self.len)
            .finish()
    }
}
fn parse(code: &str) -> Result<(SocketAddr, CertificateDer<'static>, Zeroizing<Vec<u8>>)> {
    ensure!(code.len() <= 4096, "邀请过长");
    let mut pieces = code.trim().split('|');
    ensure!(
        pieces.next() == Some("strata1"),
        "请粘贴另一台电脑生成的完整邀请"
    );
    let addr = pieces
        .next()
        .context("缺少连接地址")?
        .parse::<SocketAddr>()
        .context("地址无效")?;
    ensure!(
        private(addr.ip()) && addr.port() >= 1024,
        "需要明确的私有网络地址与端口"
    );
    let cert = B64
        .decode(pieces.next().context("缺少会话证书")?)
        .context("证书格式无效")?;
    let token = Zeroizing::new(
        B64.decode(pieces.next().context("邀请不完整")?)
            .context("邀请不完整")?,
    );
    ensure!(
        (128..=2048).contains(&cert.len()) && token.len() == 32 && pieces.next().is_none(),
        "邀请格式无效"
    );
    Ok((addr, CertificateDer::from(cert), token))
}
pub fn destination(invite: &str) -> Result<SocketAddr> {
    Ok(parse(invite)?.0)
}
impl Remote {
    pub fn connect(code: &str, m: &Meter) -> Result<Arc<Self>> {
        m.check()?;
        let (addr, cert, token) = parse(code)?;
        let mut trust = RootCertStore::empty();
        trust.add(cert.clone()).context("会话证书不正确")?;
        let config = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(trust)
            .with_no_client_auth();
        m.begin("连接共享端并验证会话证书", 0, false);
        let socket = TcpStream::connect_timeout(&addr, Duration::from_secs(8))
            .context("未连接，请检查网络、端口与邀请有效期")?;
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(Duration::from_secs(8)))?;
        socket.set_write_timeout(Some(Duration::from_secs(8)))?;
        let mut conn = ClientConnection::new(Arc::new(config), ServerName::try_from(DOMAIN)?)?;
        while conn.is_handshaking() {
            m.check()?;
            conn.complete_io(&mut &socket)
                .context("TLS 证书验证或连接失败")?;
        }
        let peer = conn
            .peer_certificates()
            .and_then(|v| v.first())
            .context("连接缺少对端身份")?;
        ensure!(peer == &cert, "对方身份与本次邀请不匹配");
        m.check()?;
        let mut tls = StreamOwned::new(conn, socket);
        tls.write_all(REQUEST)?;
        tls.write_all(&token)?;
        tls.flush()?;
        m.begin("等待另一台电脑确认只读共享", 0, false);
        tls.sock
            .set_read_timeout(Some(Duration::from_millis(350)))?;
        let end = Instant::now() + CONFIRM + Duration::from_secs(4);
        let mut response = [0u8; 20];
        let mut done = 0;
        while done < response.len() {
            m.check()?;
            ensure!(Instant::now() < end, "对端确认超时");
            match tls.read(&mut response[done..]) {
                Ok(0) => bail!("未收到共享许可，连接已关闭"),
                Ok(n) => done += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => bail!("共享端拒绝、邀请失效或连接已关闭"),
            }
        }
        ensure!(&response[..8] == RESPONSE, "共享协议版本不匹配");
        let len = u64::from_le_bytes(response[8..16].try_into()?);
        let sector = u32::from_le_bytes(response[16..20].try_into()?);
        ensure!(
            (512..=128u64 << 40).contains(&len)
                && sector.is_power_of_two()
                && (512..=65536).contains(&sector)
                && len % sector as u64 == 0,
            "共享镜像报告的容量或扇区参数异常"
        );
        tls.sock.set_read_timeout(Some(IO_LIMIT))?;
        tls.sock.set_write_timeout(Some(IO_LIMIT))?;
        m.check()?;
        Ok(Arc::new(Self {
            addr,
            len,
            sector,
            id: uuid::Uuid::new_v4(),
            wire: Mutex::new(Some(Wire {
                tls,
                cache: VecDeque::new(),
            })),
        }))
    }
    pub fn disconnect(&self) {
        if let Some(w) = self.wire.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = w.tls.sock.shutdown(Shutdown::Both);
        }
    }
    pub fn reader(self: &Arc<Self>) -> Reader {
        Box::new(View {
            source: self.clone(),
            pos: 0,
        })
    }
}
struct View {
    source: Arc<Remote>,
    pos: u64,
}
impl Read for View {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.source.len || b.is_empty() {
            return Ok(0);
        }
        let base = self.pos / (CHUNK as u64) * CHUNK as u64;
        let inner = (self.pos - base) as usize;
        let mut guard = self
            .source
            .wire
            .lock()
            .map_err(|_| io::ErrorKind::ConnectionAborted)?;
        let w = guard.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        let hit = w.cache.iter().position(|p| p.0 == base);
        let idx = if let Some(i) = hit {
            i
        } else {
            let size = (self.source.len - base).min(CHUNK as u64) as usize;
            let mut page = vec![0u8; size];
            let mut request = [0u8; 13];
            request[0] = b'R';
            request[1..9].copy_from_slice(&base.to_le_bytes());
            request[9..].copy_from_slice(&(size as u32).to_le_bytes());
            let result = (|| -> io::Result<()> {
                w.tls.write_all(&request)?;
                w.tls.flush()?;
                w.tls.read_exact(&mut page)
            })();
            if let Err(err) = result {
                *guard = None;
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    format!("共享连接已断开，{err}"),
                ));
            }
            if w.cache.len() >= 8 {
                w.cache.pop_front();
            }
            w.cache.push_back((base, page));
            w.cache.len() - 1
        };
        let data = &w.cache[idx].1;
        let copied = b.len().min(data.len() - inner);
        b[..copied].copy_from_slice(&data[inner..inner + copied]);
        self.pos += copied as u64;
        Ok(copied)
    }
}
impl Seek for View {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        let n = match p {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(delta) => self.source.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        self.pos = n;
        Ok(n)
    }
}

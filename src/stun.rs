//! Conexão direta por IPv4, sem abrir porta no roteador: descobre (STUN, RFC 5389) o endereço público que o
//! roteador deu ao socket do QUIC. Com o endereço dos dois lados (o servidor de salas troca os dois), cada um
//! manda pacotes para o outro ao mesmo tempo e os dois roteadores passam a aceitar a conversa.
//!
//! A pergunta precisa sair do mesmo socket que o QUIC usa (outro socket teria outro endereço público), então
//! este módulo embrulha o socket do quinn e separa as respostas STUN do resto.
//!
//! Também é compilado no app Android (android/core): não pode depender do resto do app.

use std::{
    collections::HashMap,
    fmt,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use quinn::{
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, Runtime, UdpPoller,
};
use tokio::sync::Notify;

/// Servidores públicos perguntados. São dois, de empresas diferentes: se cada um vir um endereço diferente, o
/// roteador muda de porta a cada destino e o endereço descoberto não serve para os amigos.
const SERVERS: [&str; 2] = ["stun.cloudflare.com:3478", "stun.l.google.com:19302"];
const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

/// O que os servidores responderam.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mapped {
    /// Endereço público deste socket.
    pub addr: Option<SocketAddrV4>,
    /// O roteador usa uma porta para cada destino: ninguém consegue adivinhar a que valeria para ele.
    pub varies: bool,
}

/// Socket do quinn que também faz perguntas STUN.
pub struct StunSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    raw: std::net::UdpSocket,
    v6: bool,
    /// Perguntas esperando resposta: identificador -> servidor.
    waiting: Mutex<HashMap<[u8; 12], SocketAddr>>,
    answers: Mutex<Vec<(SocketAddr, SocketAddrV4)>>,
    news: Notify,
    #[cfg(feature = "nat-test")]
    sim: Option<SocketAddr>,
}

impl fmt::Debug for StunSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StunSocket").field("inner", &self.inner).finish_non_exhaustive()
    }
}

/// Aceita só IPv4 público de verdade (um servidor mentiroso não faz o app apontar para a rede local).
fn is_public(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || (o[0] == 100 && (64..128).contains(&o[1])))
}

fn request(id: &[u8; 12]) -> [u8; 20] {
    let mut p = [0u8; 20];
    p[1] = 1; // Binding Request, sem atributos
    p[4..8].copy_from_slice(&COOKIE);
    p[8..].copy_from_slice(id);
    p
}

/// Resposta STUN? Devolve o identificador da pergunta e o endereço público informado.
fn parse_response(d: &[u8]) -> Option<([u8; 12], Option<SocketAddrV4>)> {
    if d.len() < 20 || d[0] != 1 || d[1] != 1 || d[4..8] != COOKIE {
        return None;
    }
    let id: [u8; 12] = d[8..20].try_into().unwrap();
    let end = (20 + u16::from_be_bytes([d[2], d[3]]) as usize).min(d.len());
    let mut i = 20;
    while i + 4 <= end {
        let (kind, len) = (u16::from_be_bytes([d[i], d[i + 1]]), u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize);
        let v = &d[i + 4..];
        // XOR-MAPPED-ADDRESS, IPv4
        if kind == 0x0020 && len >= 8 && i + 12 <= end && v[1] == 1 {
            let port = u16::from_be_bytes([v[2] ^ COOKIE[0], v[3] ^ COOKIE[1]]);
            let ip = Ipv4Addr::new(v[4] ^ COOKIE[0], v[5] ^ COOKIE[1], v[6] ^ COOKIE[2], v[7] ^ COOKIE[3]);
            return Some((id, (port != 0 && is_public(&ip)).then(|| SocketAddrV4::new(ip, port))));
        }
        i += 4 + len.div_ceil(4) * 4;
    }
    Some((id, None))
}

/// Junta as respostas (uma por servidor).
fn summarize(answers: &[(SocketAddr, SocketAddrV4)]) -> Mapped {
    let Some((_, first)) = answers.first() else { return Mapped::default() };
    Mapped { addr: Some(*first), varies: answers.iter().any(|(_, a)| a != first) }
}

fn canonical(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}

impl StunSocket {
    pub fn new(sock: std::net::UdpSocket, rt: &dyn Runtime) -> io::Result<Arc<Self>> {
        let raw = sock.try_clone()?;
        Ok(Arc::new(StunSocket {
            v6: raw.local_addr()?.is_ipv6(),
            inner: rt.wrap_udp_socket(sock)?,
            raw,
            waiting: Mutex::default(),
            answers: Mutex::default(),
            news: Notify::new(),
            #[cfg(feature = "nat-test")]
            sim: std::env::var("GAMESTREAM_TEST_NAT").ok().and_then(|s| s.parse().ok()),
        }))
    }

    /// Envia direto pelo socket, fora do QUIC.
    pub fn send_to(&self, data: &[u8], to: SocketAddr) -> io::Result<()> {
        #[cfg(feature = "nat-test")]
        if let Some(sim) = self.sim {
            return self.raw.send_to(&simulated::wrap(data, to), simulated::dest(sim, self.v6)).map(|_| ());
        }
        let to = match (self.v6, canonical(to)) {
            // IPv4 num socket IPv6 dual-stack precisa do formato ::ffff:a.b.c.d.
            (true, SocketAddr::V4(a)) => SocketAddr::new(IpAddr::V6(a.ip().to_ipv6_mapped()), a.port()),
            (false, SocketAddr::V6(_)) => return Err(io::ErrorKind::Unsupported.into()),
            (_, a) => a,
        };
        self.raw.send_to(data, to).map(|_| ())
    }

    /// Descobre o endereço público deste socket. Volta assim que os dois servidores responderem, ou com o que
    /// chegou até `limit`.
    pub async fn discover(&self, limit: Duration) -> Mapped {
        let _ = tokio::time::timeout(limit, self.ask()).await;
        self.waiting.lock().unwrap().clear();
        summarize(&std::mem::take(&mut *self.answers.lock().unwrap()))
    }

    async fn ask(&self) {
        self.answers.lock().unwrap().clear();
        let mut servers: Vec<SocketAddr> = Vec::new();
        let found = futures_join(SERVERS.map(|s| async move { tokio::net::lookup_host(s).await.ok()?.find(|a| a.is_ipv4()) })).await;
        servers.extend(found.into_iter().flatten());
        if servers.is_empty() {
            return;
        }
        loop {
            // UDP se perde: pergunta de novo a quem ainda não respondeu.
            for s in &servers {
                if self.answers.lock().unwrap().iter().any(|(a, _)| a == s) {
                    continue;
                }
                let id: [u8; 12] = rand_id();
                self.waiting.lock().unwrap().insert(id, *s);
                let _ = self.send_to(&request(&id), *s);
            }
            let again = tokio::time::sleep(Duration::from_millis(250));
            tokio::pin!(again);
            loop {
                if self.answers.lock().unwrap().len() >= servers.len() {
                    return;
                }
                tokio::select! {
                    _ = self.news.notified() => {}
                    _ = &mut again => break,
                }
            }
        }
    }

    /// Era uma resposta para uma pergunta nossa (e veio de quem perguntamos)? Guarda.
    fn take(&self, data: &[u8], from: SocketAddr) -> bool {
        let Some((id, addr)) = parse_response(data) else { return false };
        let mut w = self.waiting.lock().unwrap();
        if w.get(&id) == Some(&canonical(from)) {
            let server = w.remove(&id).unwrap();
            let mut a = self.answers.lock().unwrap();
            if let (Some(addr), false) = (addr, a.iter().any(|(s, _)| *s == server)) {
                a.push((server, addr));
                self.news.notify_one();
            }
        }
        true // resposta atrasada ou forjada: também não é do QUIC
    }
}

/// Espera as duas buscas de nome ao mesmo tempo.
async fn futures_join<T>(f: [impl std::future::Future<Output = T>; 2]) -> [T; 2] {
    let [a, b] = f;
    let (a, b) = tokio::join!(a, b);
    [a, b]
}

/// Identificador imprevisível (quem não viu a pergunta não consegue forjar a resposta).
fn rand_id() -> [u8; 12] {
    let mut id = [0u8; 12];
    rustls::crypto::ring::default_provider().secure_random.fill(&mut id).expect("gerador de números aleatórios");
    id
}

impl AsyncUdpSocket for StunSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, t: &Transmit) -> io::Result<()> {
        #[cfg(feature = "nat-test")]
        if let Some(sim) = self.sim {
            let data = simulated::wrap(t.contents, t.destination);
            return self.inner.try_send(&Transmit {
                destination: simulated::dest(sim, self.v6),
                ecn: None,
                contents: &data,
                segment_size: None,
                src_ip: None,
            });
        }
        self.inner.try_send(t)
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        let r = self.inner.poll_recv(cx, bufs, meta);
        if let Poll::Ready(Ok(n)) = &r {
            for (b, m) in bufs.iter_mut().zip(meta.iter_mut()).take(*n) {
                #[cfg(feature = "nat-test")]
                if self.sim.is_some() {
                    simulated::unwrap(b, m, self.v6);
                }
                let len = m.len.min(m.stride);
                if self.take(&b[..len], m.addr) {
                    m.len = 0; // o quinn pula pacotes vazios
                }
            }
        }
        r
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        #[cfg(feature = "nat-test")]
        if self.sim.is_some() {
            return 1;
        }
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// Só para testes (`--features nat-test`): tudo passa por um "roteador" simulado em GAMESTREAM_TEST_NAT, com o
/// endereço verdadeiro na frente de cada pacote (16 bytes de IP + 2 de porta).
#[cfg(feature = "nat-test")]
mod simulated {
    use super::*;

    const HEAD: usize = 18;

    pub fn wrap(data: &[u8], to: SocketAddr) -> Vec<u8> {
        let ip = match to.ip() {
            IpAddr::V4(a) => a.to_ipv6_mapped(),
            IpAddr::V6(a) => a,
        };
        [&ip.octets()[..], &to.port().to_be_bytes(), data].concat()
    }

    pub fn dest(sim: SocketAddr, v6: bool) -> SocketAddr {
        match sim {
            SocketAddr::V4(a) if v6 => SocketAddr::new(IpAddr::V6(a.ip().to_ipv6_mapped()), a.port()),
            a => a,
        }
    }

    pub fn unwrap(b: &mut [u8], m: &mut RecvMeta, v6: bool) {
        let (len, stride) = (m.len, m.stride.max(1));
        if len < HEAD {
            m.len = 0;
            return;
        }
        let head: [u8; HEAD] = b[..HEAD].try_into().unwrap();
        let ip = std::net::Ipv6Addr::from(<[u8; 16]>::try_from(&head[..16]).unwrap());
        let ip = if v6 { IpAddr::V6(ip) } else { ip.to_canonical() };
        // O Windows junta pacotes seguidos num só: tira o cabeçalho de cada um (todos do mesmo remetente).
        let (mut out, mut i) = (0, 0);
        while i + HEAD <= len {
            let end = (i + stride).min(len);
            if b[i..i + HEAD] != head {
                break;
            }
            b.copy_within(i + HEAD..end, out);
            out += end - i - HEAD;
            i = end;
        }
        m.len = out;
        m.stride = if stride >= len { out } else { stride - HEAD };
        m.addr = SocketAddr::new(ip, u16::from_be_bytes([head[16], head[17]]));
        m.dst_ip = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(id: &[u8; 12], ip: [u8; 4], port: u16) -> Vec<u8> {
        let mut d = vec![1, 1, 0, 20];
        d.extend(COOKIE);
        d.extend(id);
        d.extend([0x80, 0x22, 0, 3, b'a', b'b', b'c', 0]); // outro atributo antes, com enchimento
        let p = port.to_be_bytes();
        d.extend([0, 0x20, 0, 8, 0, 1, p[0] ^ COOKIE[0], p[1] ^ COOKIE[1]]);
        d.extend(ip.iter().zip(COOKIE).map(|(a, b)| a ^ b));
        d
    }

    #[test]
    fn reads_the_public_address() {
        let id = [7u8; 12];
        let d = response(&id, [186, 1, 2, 3], 41234);
        assert_eq!(parse_response(&d), Some((id, Some("186.1.2.3:41234".parse().unwrap()))));
        // Endereço que não é da internet: ignorado.
        assert_eq!(parse_response(&response(&id, [192, 168, 0, 5], 9000)), Some((id, None)));
        assert_eq!(parse_response(&response(&id, [100, 64, 0, 5], 9000)), Some((id, None)));
        // Pacotes cortados ou do QUIC não quebram nada.
        for n in 0..d.len() {
            let _ = parse_response(&d[..n]);
        }
        assert_eq!(parse_response(&[0xc0; 1200]), None);
        assert_eq!(parse_response(b"gamestream-punch"), None);
    }

    #[test]
    fn notices_a_router_that_changes_the_port() {
        let s = |x: &str| x.parse::<SocketAddr>().unwrap();
        let a = |x: &str| x.parse::<SocketAddrV4>().unwrap();
        assert_eq!(summarize(&[]), Mapped::default());
        let same = [(s("1.1.1.1:3478"), a("186.1.2.3:9000")), (s("8.8.8.8:19302"), a("186.1.2.3:9000"))];
        assert_eq!(summarize(&same), Mapped { addr: Some(a("186.1.2.3:9000")), varies: false });
        let other = [same[0], (s("8.8.8.8:19302"), a("186.1.2.3:50111"))];
        assert!(summarize(&other).varies);
    }

    #[tokio::test]
    async fn only_accepts_answers_to_its_own_questions() {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_nonblocking(true).unwrap();
        let s = StunSocket::new(sock, &quinn::TokioRuntime).unwrap();
        let server: SocketAddr = "1.1.1.1:3478".parse().unwrap();
        s.waiting.lock().unwrap().insert([1; 12], server);
        let good = response(&[1; 12], [186, 1, 2, 3], 9000);
        // Identificador desconhecido, ou remetente errado: descarta (e não passa para o QUIC).
        assert!(s.take(&response(&[2; 12], [9, 9, 9, 9], 1), server));
        assert!(s.take(&good, "6.6.6.6:3478".parse().unwrap()));
        assert!(s.answers.lock().unwrap().is_empty());
        // O endereço chega no formato IPv6 quando o socket é dual-stack.
        assert!(s.take(&good, "[::ffff:1.1.1.1]:3478".parse().unwrap()));
        assert_eq!(s.answers.lock().unwrap().len(), 1);
        assert!(!s.take(&[0x40; 60], server));
    }
}

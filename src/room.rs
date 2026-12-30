//! Sala no servidor de encontro (worker/): conexão automática sem código de resposta, código curto
//! (ex.: KX7-92B) e teste de velocidade. O servidor só troca endereços; o vídeo nunca passa por ele.
//! Sem servidor configurado ou fora do ar, o app continua funcionando com convite + código de resposta.

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;

use crate::state::{self, log};

/// Endereço do servidor de encontro publicado (worker/). Pode ser trocado por GAMESTREAM_SERVER.
pub const DEFAULT_SERVER: &str = "https://gamestream-rendezvous.gamestream.workers.dev";

const ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";

pub fn server() -> Option<String> {
    let s = std::env::var("GAMESTREAM_SERVER").unwrap_or_else(|_| DEFAULT_SERVER.to_string());
    let s = s.trim().trim_end_matches('/').to_string();
    (!s.is_empty()).then_some(s)
}

/// Código da sala: 6 caracteres derivados do SHA-256 da impressão digital do transmissor
/// (mesmo algoritmo do worker). Como o espectador confere o código contra a identidade recebida,
/// nem o servidor consegue redirecionar para outro transmissor.
pub fn code_from_fp(fp: &[u8; 32]) -> String {
    let h = Sha256::digest(fp);
    let mut n = u64::from_be_bytes(h[..8].try_into().unwrap());
    let mut code = String::new();
    for _ in 0..6 {
        code.push(ALPHABET[(n % 31) as usize] as char);
        n /= 31;
    }
    code
}

/// "KX792B" -> "KX7-92B"
pub fn display(code: &str) -> String {
    format!("{}-{}", &code[..3], &code[3..])
}

/// Aceita "KX7-92B", "kx792b", " KX7 92B " etc.
pub fn parse_code(input: &str) -> Option<String> {
    let c: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (c.len() == 6 && c.bytes().all(|b| ALPHABET.contains(&b))).then_some(c)
}

/// Segredo que vincula a sala a este computador (o primeiro a usar o código vira o dono).
pub fn load_secret() -> String {
    let p = std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_else(|_| ".".into()))
        .join("GameStream")
        .join("room-secret");
    if let Ok(s) = std::fs::read_to_string(&p) {
        if s.trim().len() >= 32 {
            return s.trim().to_string();
        }
    }
    let mut seed = Vec::new();
    for _ in 0..8 {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(Instant::now().elapsed().as_nanos() ^ std::process::id() as u128);
        seed.extend_from_slice(&h.finish().to_le_bytes());
    }
    let secret: String = Sha256::digest(&seed).iter().map(|b| format!("{b:02x}")).collect();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(&p, &secret);
    secret
}

/// Código da sala deste PC, se ele já transmitiu alguma vez (a identidade existe).
pub fn own_code() -> Option<String> {
    let dir = std::path::PathBuf::from(std::env::var("APPDATA").ok()?).join("GameStream");
    let cert = std::fs::read(dir.join("host-cert.der")).ok()?;
    let fp: [u8; 32] = Sha256::digest(&cert).into();
    Some(code_from_fp(&fp))
}

/// Segredo da sala já salvo (sem criar um novo).
pub fn saved_secret() -> Option<String> {
    let p = std::path::PathBuf::from(std::env::var("APPDATA").ok()?).join("GameStream").join("room-secret");
    let s = std::fs::read_to_string(p).ok()?.trim().to_string();
    (s.len() >= 32).then_some(s)
}

/// "Chamar amigos": a interface pede, a conexão da sala envia.
static CALL: AtomicBool = AtomicBool::new(false);

pub fn call_friends() {
    CALL.store(true, Ordering::Relaxed);
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout_read(Duration::from_secs(10))
        .user_agent(&format!("GameStream/{}", env!("CARGO_PKG_VERSION")))
        .build()
}

// ---------- transmissor ----------

/// Mantém a sala aberta enquanto existir; ao ser descartada, fecha a conexão.
pub struct RoomHost {
    stop: Arc<AtomicBool>,
    invite: Arc<Mutex<String>>,
}

impl RoomHost {
    /// Os endereços mudaram: quem entrar daqui em diante recebe o convite novo.
    pub fn set_invite(&self, invite: String) {
        *self.invite.lock().unwrap() = invite;
    }
}

impl Drop for RoomHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Abre a sala `code` no servidor e repassa os endereços dos espectadores que entrarem para `punch`
/// (o transmissor libera o firewall para eles automaticamente). Reconecta sozinho se cair.
pub fn start_host(server: String, code: String, invite: String, secret: String, punch: UnboundedSender<Vec<SocketAddr>>) -> RoomHost {
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let invite = Arc::new(Mutex::new(invite));
    let invite2 = invite.clone();
    std::thread::spawn(move || {
        let url = format!("{}/v1/room/{code}/host", server.replacen("http", "ws", 1));
        let mut backoff = 2u64;
        let mut first = true;
        while !stop2.load(Ordering::Relaxed) {
            match run_host(&url, &invite2, &secret, &punch, &stop2) {
                Ok(()) => break,
                Err(e) => {
                    state::host(|h| h.room_online = false);
                    if first || backoff >= 32 {
                        log(crate::tr!("[sala] indisponível: {e:#}", "[room] unavailable: {e:#}"));
                    }
                    first = false;
                }
            }
            for _ in 0..backoff * 10 {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            backoff = (backoff * 2).min(60);
        }
        state::host(|h| h.room_online = false);
    });
    RoomHost { stop, invite }
}

fn run_host(url: &str, invite: &Mutex<String>, secret: &str, punch: &UnboundedSender<Vec<SocketAddr>>, stop: &AtomicBool) -> Result<()> {
    use tungstenite::{stream::MaybeTlsStream, Message};
    let (mut ws, _) = tungstenite::connect(url).context(crate::i18n::t("sem conexão com o servidor de encontro"))?;
    let timeout = Some(Duration::from_millis(500));
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(timeout)?,
        MaybeTlsStream::Rustls(s) => s.get_ref().set_read_timeout(timeout)?,
        _ => {}
    }
    // O jogo/título vai junto: quem está "de olho" na sala já recebe o aviso com ele.
    let mut act = crate::activity::current();
    state::host(|h| h.activity = act.clone());
    let hello = |invite: &str, act: &Option<crate::activity::Activity>| {
        let m = serde_json::json!({
            "type": "hello",
            "invite": invite,
            "secret": secret,
            "activity": crate::activity::Activity::to_json(act),
        });
        Message::text(m.to_string())
    };
    let mut sent = invite.lock().unwrap().clone();
    ws.send(hello(&sent, &act))?;
    let mut greeted = false;
    let mut last_ping = Instant::now();
    let mut last_act = Instant::now();
    CALL.store(false, Ordering::Relaxed);
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            return Ok(());
        }
        if last_ping.elapsed() > Duration::from_secs(25) {
            // Respondido automaticamente pelo servidor, sem consumir cota.
            ws.send(Message::text("ping"))?;
            last_ping = Instant::now();
        }
        // Mudou de jogo (ou ligou o modo privacidade): atualiza o que os amigos veem.
        if last_act.elapsed() > Duration::from_secs(10) {
            last_act = Instant::now();
            let a = crate::activity::current();
            if a != act {
                act = a;
                state::host(|h| h.activity = act.clone());
                let m = serde_json::json!({ "type": "activity", "activity": crate::activity::Activity::to_json(&act) });
                ws.send(Message::text(m.to_string()))?;
            }
        }
        // Convite novo (mudou a rede): o servidor troca o antigo na mesma conexão, sem avisar ninguém.
        let now = invite.lock().unwrap().clone();
        if now != sent {
            sent = now;
            ws.send(hello(&sent, &act))?;
        }
        if CALL.swap(false, Ordering::Relaxed) {
            ws.send(Message::text(r#"{"type":"call"}"#))?;
        }
        let msg = match ws.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
            {
                continue
            }
            Err(e) => return Err(e.into()),
        };
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Close(f) => bail!("{}", f.map(|f| f.reason.to_string()).unwrap_or_default()),
            _ => continue,
        };
        if text == "pong" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        match v["type"].as_str() {
            Some("ok") => {
                state::host(|h| h.room_online = true);
                if !greeted {
                    greeted = true;
                    log(crate::i18n::t("[sala] conectada ao servidor de encontro: espectadores conectam automaticamente."));
                }
            }
            Some("punch") => {
                let addrs: Vec<SocketAddr> = v["addrs"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str()?.parse().ok()).collect())
                    .unwrap_or_default();
                if !addrs.is_empty() {
                    let _ = punch.send(addrs);
                }
            }
            // Resposta do "Chamar amigos": quantos foram chamados (-1 = cedo demais; `wait` s).
            Some("called") => {
                let n = v["n"].as_i64().unwrap_or(0) as i32;
                let wait = v["wait"].as_u64().unwrap_or(0) as u32;
                state::host(|h| h.called = Some((Instant::now(), n, wait)));
                if n >= 0 {
                    log(crate::tr!(
                        "[chamar amigos] chamado enviado para {n} amigo(s) com o GameStream aberto.",
                        "[call friends] sent to {n} friend(s) with GameStream open."
                    ));
                }
            }
            Some("error") => bail!("{}", v["error"].as_str().unwrap_or("erro")),
            _ => {}
        }
    }
}

// ---------- espectador ----------

/// Entra na sala: avisa o transmissor (que libera o firewall para `reply`) e devolve o convite dele.
pub fn join(server: &str, code: &str, reply: &[SocketAddr]) -> Result<String> {
    let body = serde_json::json!({ "reply": reply.iter().map(|a| a.to_string()).collect::<Vec<_>>() });
    let resp = agent()
        .post(&format!("{server}/v1/room/{code}/join"))
        .set("content-type", "application/json")
        .send_string(&body.to_string());
    let text = match resp {
        Ok(r) => r.into_string()?,
        Err(ureq::Error::Status(404, _)) => {
            bail!("{}", crate::i18n::t("sala não encontrada ou transmissão encerrada"))
        }
        Err(e) => return Err(e).context(crate::i18n::t("sem conexão com o servidor de encontro")),
    };
    let v: serde_json::Value = serde_json::from_str(&text)?;
    Ok(v["invite"].as_str().context(crate::i18n::t("resposta inesperada do servidor"))?.to_string())
}

// ---------- teste de velocidade ----------

/// Corpo do teste de velocidade: repete os dados até o prazo (ou até `max` bytes).
struct DeadlineReader {
    data: Arc<Vec<u8>>,
    pos: usize,
    sent: usize,
    max: usize,
    deadline: Instant,
}

impl std::io::Read for DeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.sent >= self.max || Instant::now() >= self.deadline {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - self.pos).min(self.max - self.sent).min(256 << 10);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos = (self.pos + n) % self.data.len();
        self.sent += n;
        Ok(n)
    }
}

/// Mede o upload até o servidor (Cloudflare mais próximo) por ~`secs` segundos, com 4 conexões.
pub fn speedtest(server: &str, secs: f64) -> Result<f64> {
    const CHUNK: usize = 8 << 20;
    let mut data = vec![0u8; CHUNK];
    // Dados pseudoaleatórios (não compressíveis).
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for b in data.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    let data = Arc::new(data);
    let start = Instant::now();
    let deadline = start + Duration::from_secs_f64(secs);
    let total = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let (data, total, url) = (data.clone(), total.clone(), format!("{server}/v1/speedtest"));
        handles.push(std::thread::spawn(move || -> Result<()> {
            let a = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build();
            // Um envio contínuo por conexão (poucos pedidos ao servidor, que limita pedidos por IP).
            // Cada envio vai até o prazo ou até 90 MB (limite de corpo da Cloudflare no plano gratuito).
            while Instant::now() < deadline {
                let body = DeadlineReader { data: data.clone(), pos: 0, sent: 0, max: 90 << 20, deadline };
                let r = a.post(&url).set("content-type", "application/octet-stream").send(body)?;
                let v: serde_json::Value = serde_json::from_str(&r.into_string()?)?;
                total.fetch_add(v["bytes"].as_u64().unwrap_or(0), Ordering::Relaxed);
            }
            Ok(())
        }));
    }
    let mut last_err = None;
    for h in handles {
        if let Ok(Err(e)) = h.join() {
            last_err = Some(e);
        }
    }
    let bytes = total.load(Ordering::Relaxed);
    if bytes == 0 {
        return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("nenhum dado enviado")));
    }
    Ok(bytes as f64 * 8.0 / start.elapsed().as_secs_f64() / 1e6)
}

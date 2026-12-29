//! Amigos: quem está ao vivo, o que está jogando, quem está online, e os avisos.
//!
//! Quem já assistiu a uma transmissão tem a sala dela nas "Salas recentes", e quem entrou na sua
//! transmissão também aparece lá. Com o GameStream aberto
//! (mesmo só na bandeja), o app fica "de olho" em cada uma dessas salas: uma conexão parada com o
//! servidor de encontro, sem perguntar nada. O servidor avisa na hora quando o estado da sala muda
//! (entrou/saiu do ar, mudou de jogo, o dono abriu/fechou o GameStream) e quando o transmissor
//! "chama os amigos". Aí aparece o aviso do GameStream no canto da tela (src/popup.rs); clicar nele
//! abre o GameStream já entrando na sala.
//!
//! Este PC também avisa a própria sala que está online (se já transmitiu ou assistiu alguma vez), para os
//! amigos verem o pontinho verde nas "Salas recentes" deles.
//!
//! Custo no servidor: só abrir as conexões (uma por sala recente + a de presença, ao abrir o app).
//! Conexão parada, avisos enviados pelo servidor e os pings que mantêm a conexão viva não contam
//! na cota.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, Result};

use crate::activity::Activity;

/// O que sabemos de uma sala recente agora.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoomInfo {
    pub live: bool,
    /// O dono está com o GameStream aberto (transmitindo ou não).
    pub online: bool,
    /// Jogo ou título (só ao vivo).
    pub activity: Option<Activity>,
}

/// Salas recentes (código sem hífen). Sem a sala = ainda não sabemos (sem conexão).
static ROOMS: LazyLock<Mutex<HashMap<String, RoomInfo>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Espera depois de abrir o app (no boot do Windows a rede pode ainda não estar pronta).
const FIRST: Duration = Duration::from_secs(5);
/// Ping de protocolo (não acorda a sala nem conta na cota) para a conexão não ser derrubada parada.
const KEEPALIVE: Duration = Duration::from_secs(30);
/// Saiu do ar e voltou dentro desse tempo (ex.: reiniciou a transmissão): não avisa de novo.
const QUIET_AFTER_END: Duration = Duration::from_secs(5 * 60);

pub fn rooms() -> HashMap<String, RoomInfo> {
    ROOMS.lock().unwrap().clone()
}

/// Começa a acompanhar as salas recentes (uma vez, ao abrir a interface).
pub fn start(ctx: eframe::egui::Context) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::Builder::new().name("notify".into()).spawn(move || run(ctx)).ok();
        std::thread::Builder::new().name("presence".into()).spawn(presence).ok();
    });
}

/// Decide quando avisar que entrou ao vivo (separado para dar para testar).
#[derive(Default)]
struct Tracker {
    /// Já avisado nesta "temporada ao vivo".
    notified: HashSet<String>,
    /// Desde quando está fora do ar (para não avisar de novo se só reiniciou).
    off_since: HashMap<String, Instant>,
}

impl Tracker {
    /// Nova informação sobre a sala. `true` = acabou de entrar ao vivo e merece aviso.
    fn update(&mut self, code: &str, live: bool, now: Instant) -> bool {
        if !live {
            if self.notified.contains(code) {
                self.off_since.entry(code.to_string()).or_insert(now);
            }
            return false;
        }
        match self.off_since.remove(code) {
            // Já avisado e não saiu do ar (ex.: a conexão caiu e voltou, ou só mudou de jogo): não repete.
            None if self.notified.contains(code) => false,
            // Saiu do ar há pouco e voltou (reiniciou a transmissão): não repete.
            Some(since) if now.duration_since(since) < QUIET_AFTER_END => false,
            _ => {
                self.notified.insert(code.to_string());
                true
            }
        }
    }

    /// Sala saiu da lista de recentes: esquece.
    fn keep_only(&mut self, codes: &HashSet<String>) {
        self.notified.retain(|c| codes.contains(c));
        self.off_since.retain(|c, _| codes.contains(c));
    }
}

enum Ev {
    /// Estado novo da sala (None = a conexão caiu, não sabemos).
    State(String, Option<RoomInfo>),
    /// O transmissor chamou os amigos.
    Call(String, Option<Activity>),
}

#[derive(Clone, PartialEq)]
enum Kind {
    Live,
    Call,
}

fn parse_state(v: &serde_json::Value) -> RoomInfo {
    let live = v["live"].as_bool() == Some(true);
    RoomInfo {
        live,
        // Servidor de antes da presença não manda "online": ao vivo já é online.
        online: v["online"].as_bool().unwrap_or(false) || live,
        activity: if live { Activity::from_json(&v["activity"]) } else { None },
    }
}

/// Conexão que cai sozinha: tenta de novo esperando cada vez mais (e bem devagar se o servidor
/// não tiver o recurso ou recusar).
fn keep_connected(stop: &AtomicBool, mut once: impl FnMut() -> Result<()>, mut on_drop: impl FnMut()) {
    let mut backoff = 5u64;
    while !stop.load(Ordering::Relaxed) {
        let began = Instant::now();
        let r = once();
        on_drop();
        if r.is_ok() {
            break;
        }
        // Ficou conectado um bom tempo: a queda foi pontual, tenta logo de novo.
        if began.elapsed() > Duration::from_secs(120) {
            backoff = 5;
        }
        if matches!(&r, Err(e) if e.to_string() == "slow") {
            backoff = 3600;
        }
        for _ in 0..backoff {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        backoff = if backoff >= 3600 { 3600 } else { (backoff * 2).min(600) };
    }
}

type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

fn connect(url: &str) -> Result<Ws> {
    use tungstenite::stream::MaybeTlsStream;
    let ws = match tungstenite::connect(url) {
        Ok((ws, _)) => ws,
        // Servidor antigo (sem esse recurso): tenta bem de vez em quando.
        Err(tungstenite::Error::Http(r)) if r.status() == 404 => bail!("slow"),
        Err(e) => return Err(e.into()),
    };
    let timeout = Some(Duration::from_secs(1));
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(timeout)?,
        MaybeTlsStream::Rustls(s) => s.get_ref().set_read_timeout(timeout)?,
        _ => {}
    }
    Ok(ws)
}

/// Lê a próxima mensagem de texto (None = nada em 1 s). Mantém a conexão viva com pings.
fn next_text(ws: &mut Ws, last_ping: &mut Instant) -> Result<Option<String>> {
    use tungstenite::Message;
    if last_ping.elapsed() > KEEPALIVE {
        ws.send(Message::Ping(Default::default()))?;
        *last_ping = Instant::now();
    }
    match ws.read() {
        Ok(Message::Text(t)) => Ok(Some(t.to_string())),
        Ok(Message::Close(f)) => {
            // 4003 = a sala não é deste PC (ou nunca foi aberta no servidor): não insiste.
            if f.as_ref().is_some_and(|f| u16::from(f.code) == 4003) {
                bail!("slow");
            }
            bail!("closed")
        }
        Ok(_) => Ok(None),
        Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Uma conexão "de olho" numa sala.
fn watch(server: String, code: String, stop: Arc<AtomicBool>, tx: mpsc::Sender<Ev>) {
    let url = format!("{}/v1/room/{code}/watch", server.replacen("http", "ws", 1));
    keep_connected(
        &stop,
        || {
            let mut ws = connect(&url)?;
            let mut last_ping = Instant::now();
            loop {
                if stop.load(Ordering::Relaxed) {
                    let _ = ws.close(None);
                    return Ok(());
                }
                let Some(t) = next_text(&mut ws, &mut last_ping)? else { continue };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else { continue };
                match v["type"].as_str() {
                    Some("state") => {
                        let _ = tx.send(Ev::State(code.clone(), Some(parse_state(&v))));
                    }
                    Some("call") => {
                        let _ = tx.send(Ev::Call(code.clone(), Activity::from_json(&v["activity"])));
                    }
                    _ => {}
                }
            }
        },
        || {
            let _ = tx.send(Ev::State(code.clone(), None));
        },
    );
}

/// Cria a sala deste PC, se ele nunca transmitiu, para poder aparecer nos amigos de quem ele assiste.
/// O servidor só reconhece uma sala depois que ela abre uma vez: abre e fecha na hora, antes de alguém
/// conhecer o código (ninguém recebe um aviso falso de "ao vivo"). Bloqueia por até alguns segundos.
pub fn ensure_own_room() -> Result<()> {
    if crate::room::own_code().is_some() {
        return Ok(());
    }
    let id = crate::net::load_identity()?;
    let (code, secret) = (crate::room::code_from_fp(&id.fingerprint), crate::room::load_secret());
    let Some(server) = crate::room::server() else { return Ok(()) };
    let mut ws = connect(&format!("{}/v1/room/{code}/host", server.replacen("http", "ws", 1)))?;
    let invite = crate::invite::encode(&["127.0.0.1:1".parse()?], &id.fingerprint);
    ws.send(tungstenite::Message::text(serde_json::json!({ "type": "hello", "invite": invite, "secret": secret }).to_string()))?;
    let (began, mut last_ping) = (Instant::now(), Instant::now());
    while began.elapsed() < Duration::from_secs(4) {
        if next_text(&mut ws, &mut last_ping)?.is_some() {
            break;
        }
    }
    let _ = ws.close(None);
    let _ = ws.flush();
    Ok(())
}

/// Avisa a própria sala que este PC está com o GameStream aberto (os amigos veem "online").
/// Só para quem já transmitiu ou assistiu alguém (tem sala e segredo).
fn presence() {
    std::thread::sleep(FIRST);
    let (code, secret, server) = loop {
        if let (Some(c), Some(s), Some(v)) = (crate::room::own_code(), crate::room::saved_secret(), crate::room::server()) {
            break (c, s, v);
        }
        // A sala nasce quando a pessoa transmite ou assiste pela primeira vez: dá tempo de o servidor
        // reconhecê-la antes de avisar.
        std::thread::sleep(Duration::from_secs(10));
        if crate::room::own_code().is_some() {
            std::thread::sleep(Duration::from_secs(10));
        }
    };
    let url = format!("{}/v1/room/{code}/presence", server.replacen("http", "ws", 1));
    let never = AtomicBool::new(false);
    keep_connected(
        &never,
        || {
            use tungstenite::Message;
            let mut ws = connect(&url)?;
            ws.send(Message::text(serde_json::json!({ "type": "presence", "secret": secret }).to_string()))?;
            let mut last_ping = Instant::now();
            loop {
                next_text(&mut ws, &mut last_ping)?;
            }
        },
        || {},
    );
}

fn run(ctx: eframe::egui::Context) {
    std::thread::sleep(FIRST);
    let (tx, rx) = mpsc::channel::<Ev>();
    let mut watchers: HashMap<String, Arc<AtomicBool>> = HashMap::new();
    let mut tracker = Tracker::default();
    let mut last_sync = Instant::now() - Duration::from_secs(60);
    let mut last_announce = Instant::now() - Duration::from_secs(60);
    let mut pending: Vec<(String, Kind, Option<Activity>, Instant)> = Vec::new();
    loop {
        // Acompanha as salas recentes atuais (entrou numa sala nova, removeu uma da lista...).
        if last_sync.elapsed() > Duration::from_secs(3) {
            last_sync = Instant::now();
            let codes: HashSet<String> = crate::settings::recent().into_iter().map(|r| r.code).collect();
            watchers.retain(|c, stop| {
                let keep = codes.contains(c);
                if !keep {
                    stop.store(true, Ordering::Relaxed);
                    ROOMS.lock().unwrap().remove(c);
                }
                keep
            });
            if let Some(server) = crate::room::server() {
                for c in &codes {
                    if !watchers.contains_key(c) {
                        let stop = Arc::new(AtomicBool::new(false));
                        watchers.insert(c.clone(), stop.clone());
                        let (server, code, tx) = (server.clone(), c.clone(), tx.clone());
                        std::thread::Builder::new().name("notify-watch".into()).spawn(move || watch(server, code, stop, tx)).ok();
                    }
                }
            }
            tracker.keep_only(&codes);
        }

        // Avisos na fila: um de cada vez (cada um some antes do próximo), e esperando o jogo sair
        // da tela cheia exclusiva (até 30 min; depois disso não faz mais sentido avisar).
        pending.retain(|p| p.3.elapsed() < Duration::from_secs(30 * 60));
        if let Some((code, kind, act, _)) = pending.first().cloned() {
            if last_announce.elapsed() > Duration::from_secs(6) && announce(&code, &kind, act) {
                pending.remove(0);
                last_announce = Instant::now();
            }
        }

        let Ok(ev) = rx.recv_timeout(Duration::from_secs(if pending.is_empty() { 3 } else { 1 })) else { continue };
        match ev {
            Ev::State(code, info) if watchers.contains_key(&code) => match info {
                None => {
                    ROOMS.lock().unwrap().remove(&code);
                }
                Some(info) => {
                    if tracker.update(&code, info.live, Instant::now()) {
                        pending.retain(|p| p.0 != code);
                        pending.push((code.clone(), Kind::Live, info.activity.clone(), Instant::now()));
                    }
                    if !info.live {
                        pending.retain(|p| p.0 != code); // saiu do ar antes de dar para avisar
                    }
                    let prev = ROOMS.lock().unwrap().insert(code.clone(), info.clone());
                    if prev.as_ref() != Some(&info) {
                        let what = match (&info.live, &info.online, &info.activity) {
                            (true, _, Some(a)) => format!("ao vivo ({})", a.text),
                            (true, ..) => "ao vivo".to_string(),
                            (false, true, _) => "online".to_string(),
                            _ => "offline".to_string(),
                        };
                        crate::logfile::write(&format!("[amigos] {}: {what}", crate::room::display(&code)));
                    }
                }
            },
            Ev::Call(code, act) if watchers.contains_key(&code) => {
                pending.retain(|p| p.0 != code);
                pending.push((code, Kind::Call, act, Instant::now()));
            }
            _ => {}
        }
        ctx.request_repaint();
    }
}

/// Textos do aviso: (título, texto).
fn texts(name: &str, kind: &Kind, act: &Option<Activity>) -> (String, String) {
    let game = act.as_ref().filter(|a| a.kind == "game").map(|a| a.text.as_str());
    let title = act.as_ref().filter(|a| a.kind == "title").map(|a| a.text.as_str());
    match (kind, game, title) {
        (Kind::Live, Some(g), _) => (crate::tr!("{} está jogando {}", "{} is playing {}", name, g), crate::tr!("Começou a transmitir agora. Clique para assistir.", "Just started streaming. Click to watch.")),
        (Kind::Live, _, Some(t)) => (crate::tr!("{} está ao vivo", "{} is live", name), crate::tr!("\"{}\". Clique para assistir.", "\"{}\". Click to watch.", t)),
        (Kind::Live, ..) => (crate::tr!("{} está ao vivo", "{} is live", name), crate::tr!("Começou a transmitir agora. Clique para assistir.", "Just started streaming. Click to watch.")),
        (Kind::Call, Some(g), _) => (crate::tr!("{} está te chamando", "{} is calling you", name), crate::tr!("Jogando {}. Clique para assistir.", "Playing {}. Click to watch.", g)),
        (Kind::Call, _, Some(t)) => (crate::tr!("{} está te chamando", "{} is calling you", name), crate::tr!("\"{}\". Clique para assistir.", "\"{}\". Click to watch.", t)),
        (Kind::Call, ..) => (crate::tr!("{} está te chamando", "{} is calling you", name), crate::tr!("Está ao vivo agora. Clique para assistir.", "Live now. Click to watch.")),
    }
}

/// Avisa agora. `false` = melhor esperar (jogo em tela cheia exclusiva): tentar de novo depois.
fn announce(code: &str, kind: &Kind, act: Option<Activity>) -> bool {
    if !crate::settings::notify_live() {
        return true;
    }
    if !crate::popup::can_show_now() {
        return false;
    }
    let recent = crate::settings::recent();
    // Não avisa da sala que você já está assistindo nem da sua própria.
    let watching = crate::state::view(|v| v.phase == crate::state::ViewPhase::Connected);
    let own = crate::state::host(|h| h.room.clone()).map(|r| r.replace('-', ""));
    if (watching && crate::settings::last_watched().is_some_and(|r| r.code == code)) || own.as_deref() == Some(code) {
        return true;
    }
    // Chamado de quem já saiu do ar (ficou na fila): não faz sentido.
    if *kind == Kind::Call && ROOMS.lock().unwrap().get(code).is_some_and(|r| !r.live) {
        return true;
    }
    let name = recent.iter().find(|r| r.code == code).map(|r| r.name.clone()).filter(|n| !n.is_empty());
    let name = name.unwrap_or_else(|| crate::room::display(code));
    let (title, body) = texts(&name, kind, &act);
    crate::state::log(format!("[aviso] {title}"));
    let avatar = crate::settings::recent_avatar(code);
    crate::tray::popup(&title, &body, code, avatar.as_deref().map(|v| v.as_slice()));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avisa_so_quando_entra_ao_vivo() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        assert!(!t.update("AAA111", false, s(0)));
        assert!(t.update("AAA111", true, s(60)));
        // Mesma informação de novo (a conexão caiu e voltou, ou mudou de jogo): não repete.
        assert!(!t.update("AAA111", true, s(120)));
        // Caiu e voltou logo (reiniciou a transmissão): não repete.
        assert!(!t.update("AAA111", false, s(180)));
        assert!(!t.update("AAA111", true, s(240)));
        // Ficou fora do ar mais de 5 min: na próxima vez avisa de novo.
        assert!(!t.update("AAA111", false, s(300)));
        assert!(t.update("AAA111", true, s(700)));
    }

    #[test]
    fn ja_ao_vivo_ao_abrir_avisa() {
        let mut t = Tracker::default();
        assert!(t.update("AAA111", true, Instant::now()));
        assert!(t.update("BBB222", true, Instant::now()));
    }

    #[test]
    fn esquece_salas_removidas() {
        let mut t = Tracker::default();
        let now = Instant::now();
        assert!(t.update("AAA111", true, now));
        t.keep_only(&HashSet::new());
        assert!(t.update("AAA111", true, now));
    }

    #[test]
    fn estado_da_sala() {
        let v = serde_json::json!({ "type": "state", "live": true, "online": true, "activity": { "kind": "game", "text": "Dota 2" } });
        let r = parse_state(&v);
        assert!(r.live && r.online);
        assert_eq!(r.activity.unwrap().text, "Dota 2");
        // Servidor antigo (sem "online"): ao vivo conta como online.
        let r = parse_state(&serde_json::json!({ "type": "state", "live": true }));
        assert!(r.online);
        let r = parse_state(&serde_json::json!({ "type": "state", "live": false, "online": true, "activity": { "kind": "game", "text": "x" } }));
        assert!(!r.live && r.online && r.activity.is_none());
    }

    #[test]
    fn textos_do_aviso() {
        crate::settings::set_en(false);
        let g = Some(Activity { kind: "game".into(), text: "League of Legends".into() });
        assert_eq!(texts("Ana", &Kind::Live, &g).0, "Ana está jogando League of Legends");
        assert_eq!(texts("Ana", &Kind::Call, &g).0, "Ana está te chamando");
        assert_eq!(texts("Ana", &Kind::Live, &None).0, "Ana está ao vivo");
    }
}

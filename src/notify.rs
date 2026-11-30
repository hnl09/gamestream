//! "Fulano está ao vivo": aviso do Windows quando alguém das suas "Salas recentes" começa a
//! transmitir.
//!
//! Quem já assistiu a uma transmissão tem a sala dela nas "Salas recentes". Com o GameStream aberto
//! (mesmo só na bandeja), o app fica "de olho" em cada uma dessas salas: uma conexão parada com o
//! servidor de encontro, sem perguntar nada. Quando o transmissor entra ao vivo, o próprio servidor
//! avisa todo mundo que está de olho na mesma hora, e aparece o aviso do GameStream no canto da
//! tela (src/popup.rs). Clicar nele abre o GameStream já entrando na sala.
//!
//! Custo no servidor: só abrir as conexões (uma por sala recente, ao abrir o app). Conexão parada,
//! avisos enviados pelo servidor e os pings que mantêm a conexão viva não contam na cota.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, Result};

/// Salas recentes ao vivo agora (código sem hífen -> ao vivo). Sem a sala = ainda não sabemos.
static LIVE: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Espera depois de abrir o app (no boot do Windows a rede pode ainda não estar pronta).
const FIRST: Duration = Duration::from_secs(5);
/// Ping de protocolo (não acorda a sala nem conta na cota) para a conexão não ser derrubada parada.
const KEEPALIVE: Duration = Duration::from_secs(30);
/// Saiu do ar e voltou dentro desse tempo (ex.: reiniciou a transmissão): não avisa de novo.
const QUIET_AFTER_END: Duration = Duration::from_secs(5 * 60);

pub fn live() -> HashMap<String, bool> {
    LIVE.lock().unwrap().clone()
}

/// Começa a acompanhar as salas recentes (uma vez, ao abrir a interface).
pub fn start(ctx: eframe::egui::Context) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::Builder::new().name("notify".into()).spawn(move || run(ctx)).ok();
    });
}

/// Decide quando avisar (separado para dar para testar).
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
            // Já avisado e não saiu do ar (ex.: a conexão caiu e voltou): não repete.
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

/// Uma conexão "de olho" numa sala: manda (código, ao vivo?) e (código, None) quando cai.
fn watch(server: String, code: String, stop: Arc<AtomicBool>, tx: mpsc::Sender<(String, Option<bool>)>) {
    let url = format!("{}/v1/room/{code}/watch", server.replacen("http", "ws", 1));
    let mut backoff = 5u64;
    while !stop.load(Ordering::Relaxed) {
        let began = Instant::now();
        let r = watch_once(&url, &code, &stop, &tx);
        let _ = tx.send((code.clone(), None));
        if r.is_ok() {
            break;
        }
        // Ficou conectado um bom tempo: a queda foi pontual, tenta logo de novo.
        if began.elapsed() > Duration::from_secs(120) {
            backoff = 5;
        }
        // Servidor antigo (sem esse recurso): tenta bem de vez em quando.
        if matches!(&r, Err(e) if e.to_string() == "old server") {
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

fn watch_once(url: &str, code: &str, stop: &AtomicBool, tx: &mpsc::Sender<(String, Option<bool>)>) -> Result<()> {
    use tungstenite::{stream::MaybeTlsStream, Message};
    let mut ws = match tungstenite::connect(url) {
        Ok((ws, _)) => ws,
        Err(tungstenite::Error::Http(r)) if r.status() == 404 => bail!("old server"),
        Err(e) => return Err(e.into()),
    };
    let timeout = Some(Duration::from_secs(1));
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(timeout)?,
        MaybeTlsStream::Rustls(s) => s.get_ref().set_read_timeout(timeout)?,
        _ => {}
    }
    let mut last_ping = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            return Ok(());
        }
        if last_ping.elapsed() > KEEPALIVE {
            ws.send(Message::Ping(Default::default()))?;
            last_ping = Instant::now();
        }
        let msg = match ws.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(e) => return Err(e.into()),
        };
        match msg {
            Message::Text(t) => {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(t.as_ref()) else { continue };
                if v["type"] == "state" {
                    let _ = tx.send((code.to_string(), Some(v["live"].as_bool() == Some(true))));
                }
            }
            Message::Close(_) => bail!("closed"),
            _ => {}
        }
    }
}

fn run(ctx: eframe::egui::Context) {
    std::thread::sleep(FIRST);
    let (tx, rx) = mpsc::channel::<(String, Option<bool>)>();
    let mut watchers: HashMap<String, Arc<AtomicBool>> = HashMap::new();
    let mut tracker = Tracker::default();
    let mut last_sync = Instant::now() - Duration::from_secs(60);
    let mut last_announce = Instant::now() - Duration::from_secs(60);
    let mut pending: Vec<(String, Instant)> = Vec::new();
    loop {
        // Acompanha as salas recentes atuais (entrou numa sala nova, removeu uma da lista...).
        if last_sync.elapsed() > Duration::from_secs(3) {
            last_sync = Instant::now();
            let codes: HashSet<String> = crate::settings::recent().into_iter().map(|r| r.code).collect();
            watchers.retain(|c, stop| {
                let keep = codes.contains(c);
                if !keep {
                    stop.store(true, Ordering::Relaxed);
                    LIVE.lock().unwrap().remove(c);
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
        pending.retain(|(_, since)| since.elapsed() < Duration::from_secs(30 * 60));
        if let Some((code, _)) = pending.first().cloned() {
            if last_announce.elapsed() > Duration::from_secs(6) && announce(&code) {
                pending.remove(0);
                last_announce = Instant::now();
            }
        }

        let Ok((code, state)) = rx.recv_timeout(Duration::from_secs(if pending.is_empty() { 3 } else { 1 })) else { continue };
        if !watchers.contains_key(&code) {
            continue; // conexão de uma sala que já saiu da lista
        }
        match state {
            None => {
                LIVE.lock().unwrap().remove(&code);
            }
            Some(on) => {
                LIVE.lock().unwrap().insert(code.clone(), on);
                if tracker.update(&code, on, Instant::now()) {
                    pending.retain(|(c, _)| c != &code);
                    pending.push((code.clone(), Instant::now()));
                }
                if !on {
                    pending.retain(|(c, _)| c != &code); // saiu do ar antes de dar para avisar
                }
            }
        }
        ctx.request_repaint();
    }
}

/// Avisa agora. `false` = melhor esperar (jogo em tela cheia exclusiva): tentar de novo depois.
fn announce(code: &str) -> bool {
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
    if (watching && recent.first().is_some_and(|r| r.code == code)) || own.as_deref() == Some(code) {
        return true;
    }
    let name = recent.iter().find(|r| r.code == code).map(|r| r.name.clone()).filter(|n| !n.is_empty());
    let name = name.unwrap_or_else(|| crate::room::display(code));
    let title = crate::tr!("{} está ao vivo", "{} is live", name);
    let body = crate::tr!("Começou a transmitir agora. Clique para assistir.", "Just started streaming. Click to watch.");
    let avatar = crate::settings::recent_avatar(code);
    let png = avatar.as_deref().map(|v| v.as_slice());
    crate::state::log(crate::tr!("[aviso] {} está ao vivo.", "[notice] {} is live.", name));
    crate::tray::popup(&title, &body, code, png);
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
        // Mesma informação de novo (a conexão caiu e voltou com a sala ainda ao vivo): não repete.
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
}

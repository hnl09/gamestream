//! Host: captura a tela (DXGI, na GPU) + encoda HEVC no encoder de hardware via FFmpeg,
//! captura o áudio do sistema e distribui para todos os viewers via QUIC.
//! Bitrate automático: reduz quando algum viewer perde pacotes/fica para trás, sobe aos poucos quando está tudo limpo.

use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    sync::{broadcast, watch},
};

use crate::{
    audio,
    control::{self, ChatMsg},
    invite, net,
    sources::{self, Capture, Source},
    state::{self, log},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const MIN_BITRATE: u32 = 3;

/// Canal para os códigos de resposta enquanto há uma transmissão ativa.
static PUNCH: std::sync::LazyLock<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Vec<SocketAddr>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

/// Sala de espera e remoção de espectadores (comandos vindos da interface).
static NEXT_PENDING: AtomicU64 = AtomicU64::new(1);
static DECISIONS: std::sync::LazyLock<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<bool>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static CONNS: std::sync::LazyLock<Mutex<HashMap<String, quinn::Connection>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static BANNED: std::sync::LazyLock<Mutex<std::collections::HashSet<std::net::IpAddr>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

/// Chat da transmissão atual (mensagens do transmissor e de todos os espectadores).
static CHAT: std::sync::LazyLock<Mutex<Option<broadcast::Sender<ChatMsg>>>> = std::sync::LazyLock::new(|| Mutex::new(None));
/// Tokens de reconexão: quem já foi aprovado volta sem passar pela sala de espera.
static TOKENS: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));
/// Espectadores conectados (chave = endereço): o que é preciso para removê-los.
static SLOTS: std::sync::LazyLock<Mutex<HashMap<String, Slot>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Quem está na transmissão (transmissor + espectadores aprovados), com avatar. Toda mudança vai
/// para todos pelo canal ROSTER.
struct MemberEntry {
    m: state::Member,
    avatar: Option<Arc<Vec<u8>>>,
}
static MEMBERS: std::sync::LazyLock<Mutex<Vec<MemberEntry>>> = std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
static ROSTER: std::sync::LazyLock<Mutex<Option<broadcast::Sender<serde_json::Value>>>> = std::sync::LazyLock::new(|| Mutex::new(None));
static NEXT_MEMBER: AtomicU64 = AtomicU64::new(1);

fn roster_json() -> serde_json::Value {
    let list: Vec<serde_json::Value> = MEMBERS
        .lock()
        .unwrap()
        .iter()
        .map(|e| serde_json::json!({ "id": e.m.id, "name": e.m.name, "host": e.m.host }))
        .collect();
    serde_json::json!({ "t": "roster", "list": list })
}

/// Quem está na sala e os avatares (para a coluna de avatares da prévia).
fn members_snapshot() -> (Vec<state::Member>, HashMap<String, Arc<Vec<u8>>>) {
    let m = MEMBERS.lock().unwrap();
    (m.iter().map(|e| e.m.clone()).collect(), m.iter().filter_map(|e| Some((e.m.id.clone(), e.avatar.clone()?))).collect())
}

fn publish_roster() {
    if let Some(tx) = ROSTER.lock().unwrap().as_ref() {
        let _ = tx.send(roster_json());
    }
}

fn avatar_msg(id: &str, png: &[u8]) -> serde_json::Value {
    serde_json::json!({ "t": "avatar", "id": id, "png": crate::avatar::to_b64(png) })
}

struct Slot {
    /// Hash da chave do espectador (para esquecê-lo ao remover).
    trust: Option<String>,
    name: String,
    token: String,
}

/// Pedido de encerrar a transmissão (comando "stop" no terminal).
static STOP_REQUEST: std::sync::LazyLock<tokio::sync::Notify> = std::sync::LazyLock::new(tokio::sync::Notify::new);

/// Encerra a transmissão atual como o botão "Parar" (os espectadores recebem o aviso).
pub fn request_stop() {
    STOP_REQUEST.notify_one();
}

/// Envia uma mensagem no chat como transmissor.
pub fn send_chat(text: &str) {
    if let (Some(tx), Some(text)) = (CHAT.lock().unwrap().as_ref(), control::clean_text(text)) {
        let _ = tx.send(ChatMsg { id: "h".into(), from: crate::settings::nick(), text, react: false, ping: None, draw: None });
    }
}

/// Envia uma reação como transmissor.
pub fn send_react(r: &str) {
    if let (Some(tx), Some(r)) = (CHAT.lock().unwrap().as_ref(), control::clean_react(r)) {
        let _ = tx.send(ChatMsg { id: "h".into(), from: crate::settings::nick(), text: r, react: true, ping: None, draw: None });
    }
}

/// Aponta um lugar no vídeo (pré-visualização do transmissor).
/// Desenho rápido do transmissor (pela janela de pré-visualização).
pub fn send_draw(pts: Vec<(f32, f32)>) {
    if let Some(tx) = CHAT.lock().unwrap().as_ref() {
        let _ = tx.send(ChatMsg { id: "h".into(), from: crate::settings::nick(), text: String::new(), react: false, ping: None, draw: Some(pts) });
    }
}

/// Ajuste de imagem escolhido pelo transmissor: vale para quem assiste (cada um pode trocar só para si).
static IMAGE: std::sync::LazyLock<Mutex<control::Image>> = std::sync::LazyLock::new(|| Mutex::new(control::Image::default()));

pub fn image() -> control::Image {
    *IMAGE.lock().unwrap()
}

pub fn set_image(img: control::Image) {
    if std::mem::replace(&mut *IMAGE.lock().unwrap(), img) == img {
        return;
    }
    if let Some(tx) = ROSTER.lock().unwrap().as_ref() {
        let _ = tx.send(img.to_json());
        log(crate::tr!("[imagem] ajuste para quem assiste: {}", "[image] adjustment for viewers: {}", img.describe()));
    }
}

/// Modo privacidade: os espectadores veem "Volto já" (sem imagem nem som) até desligar.
static PRIVACY: AtomicBool = AtomicBool::new(false);

pub fn privacy() -> bool {
    PRIVACY.load(Ordering::Relaxed)
}

pub fn set_privacy(on: bool) {
    if state::host(|h| h.invite.is_none()) {
        return; // não está transmitindo
    }
    if PRIVACY.swap(on, Ordering::Relaxed) == on {
        return;
    }
    crate::audio::MUTE.store(on, Ordering::Relaxed);
    state::host(|h| h.privacy = on);
    if let Some(tx) = ROSTER.lock().unwrap().as_ref() {
        let _ = tx.send(serde_json::json!({ "t": "privacy", "on": on }));
    }
    if on {
        log(crate::i18n::t("[privacidade] ligado: os espectadores veem \"Volto já\" (sem imagem e sem som). Ctrl+F9 desliga."));
    } else {
        log(crate::i18n::t("[privacidade] desligado: a transmissão voltou."));
    }
    crate::sounds::play(crate::sounds::Sound::Saved);
}

pub fn toggle_privacy() {
    set_privacy(!privacy());
}

/// Salva os últimos 30 s da transmissão (Ctrl+F10).
pub fn save_replay() {
    crate::record::save_replay();
}

pub fn toggle_record() {
    crate::record::toggle_record();
}

pub fn send_ping(x: f32, y: f32) {
    if let Some(tx) = CHAT.lock().unwrap().as_ref() {
        if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
            let _ = tx.send(ChatMsg { id: "h".into(), from: crate::settings::nick(), text: String::new(), react: false, ping: Some((x, y)), draw: None });
        }
    }
}

/// Chave de um espectador conectado pelo nome ou pelo IP (comandos do terminal).
pub fn find_viewer(who: &str) -> Option<String> {
    let who = who.trim();
    SLOTS
        .lock()
        .unwrap()
        .iter()
        .find(|(key, slot)| slot.name == who || key.parse::<SocketAddr>().is_ok_and(|a| a.ip().to_canonical().to_string() == who))
        .map(|(key, _)| key.clone())
}

/// Aprova (true) ou recusa (false) um espectador na sala de espera.
pub fn decide(id: u64, approve: bool) {
    if let Some(tx) = DECISIONS.lock().unwrap().remove(&id) {
        let _ = tx.send(approve);
    }
}

/// Remove um espectador conectado e bloqueia o endereço dele até o fim da transmissão.
pub fn kick(key: &str) {
    if let Some(slot) = SLOTS.lock().unwrap().get(key) {
        TOKENS.lock().unwrap().remove(&slot.token);
        // Removido: deixa de entrar direto nas próximas transmissões.
        if let Some(h) = &slot.trust {
            crate::settings::untrust(h);
        }
    }
    if let Some(conn) = CONNS.lock().unwrap().remove(key) {
        BANNED.lock().unwrap().insert(conn.remote_address().ip().to_canonical());
        conn.close(2u32.into(), b"removido pelo transmissor");
    }
}

/// Libera um espectador a partir do código de resposta dele (GS-R-...). Retorna quantos endereços.
pub fn release_viewer(code: &str) -> Result<usize> {
    let addrs = invite::decode_reply(code)?;
    let n = addrs.len();
    PUNCH
        .lock()
        .unwrap()
        .as_ref()
        .context(crate::i18n::t("nenhuma transmissão ativa"))?
        .send(addrs)
        .map_err(|_| anyhow::anyhow!(crate::i18n::t("nenhuma transmissão ativa")))?;
    Ok(n)
}

/// Fonte transmitida agora (para o "jogando ..." que os amigos veem no aviso; src/activity.rs).
static LIVE_SOURCE: Mutex<Option<Source>> = Mutex::new(None);

pub fn live_source() -> Option<Source> {
    LIVE_SOURCE.lock().unwrap().clone()
}

fn set_live_source(s: &Source) {
    *LIVE_SOURCE.lock().unwrap() = Some(s.clone());
}

/// "Seguir o jogo": transmitindo um launcher, troca sozinho para o jogo que ele abrir (e volta).
static FOLLOW: AtomicBool = AtomicBool::new(false);
/// Muda quando a pessoa escolhe outra fonte (o "seguir o jogo" recomeça a partir dela).
static USER_SWITCH: AtomicU64 = AtomicU64::new(0);

pub fn set_follow(on: bool) {
    FOLLOW.store(on, Ordering::Relaxed);
}

pub fn follow_enabled() -> bool {
    FOLLOW.load(Ordering::Relaxed)
}

/// Quanto esperar pela descoberta do endereço público (normalmente responde em poucos milissegundos).
const STUN_LIMIT: Duration = Duration::from_millis(1500);

fn invite_text(addrs: &[invite::Addr], fp: &[u8; 32]) -> String {
    invite::encode(&addrs.iter().map(|(a, _, _)| *a).collect::<Vec<_>>(), fp)
}

/// Lista de endereços para mostrar a quem transmite.
fn reach_text(addrs: &[invite::Addr]) -> Vec<String> {
    let mut reach: Vec<String> = addrs.iter().map(|(a, _, label)| format!("{label}: {a}")).collect();
    if !addrs.iter().any(|(_, kind, _)| kind.is_internet()) {
        reach.push(crate::i18n::t("⚠ Nenhum endereço acessível pela internet foi encontrado; apenas conexões na rede local são possíveis. Consulte a seção \"Conexão pela internet\" do LEIA-ME.").into());
    } else if addrs.iter().any(|(_, kind, _)| *kind == invite::AddrKind::PublicV6) {
        reach.push(crate::i18n::t("Obs.: conexões IPv6 exigem que o espectador também tenha IPv6 e que o modem permita conexões de entrada.").into());
    }
    reach
}

/// A rede mudou durante a transmissão (ex.: o Tailscale foi ligado depois): atualiza o convite e a sala,
/// sem derrubar quem já está assistindo. Nunca termina.
async fn watch_addrs(
    port: u16,
    sock: &crate::stun::StunSocket,
    router: Option<invite::Addr>,
    mut direct: Option<invite::Addr>,
    mut current: Vec<invite::Addr>,
    fp: [u8; 32],
    room: Option<&crate::room::RoomHost>,
) {
    let mut pending: Option<Vec<invite::Addr>> = None;
    let (mut round, mut silent) = (0u32, 0u32);
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        // A cada 15 s: mantém aberta a porta que o roteador deu a este socket (ele a esquece se ficar parada)
        // e percebe se o endereço público mudou.
        round += 1;
        if round % 5 == 0 {
            let found = sock.discover(STUN_LIMIT).await;
            // Uma ou outra pergunta sem resposta é só pacote perdido.
            silent = if found.addr.is_some() { 0 } else { silent + 1 };
            if found.addr.is_some() || silent >= 3 {
                direct = invite::direct_addr(&found);
            }
        }
        let Ok(local) = tokio::task::spawn_blocking(move || invite::local_addrs(port)).await else { continue };
        // Sem rede nenhuma por um instante: mantém o convite até ela voltar.
        if local.is_empty() {
            pending = None;
            continue;
        }
        let new = invite::collect(router.iter().chain(&direct), local);
        if invite::same_addrs(&new, &current) {
            pending = None;
            continue;
        }
        // Só vale quando a mesma lista aparece duas vezes seguidas (a rede pode estar no meio da troca).
        if !pending.as_ref().is_some_and(|p| invite::same_addrs(p, &new)) {
            pending = Some(new);
            continue;
        }
        pending = None;
        let (text, reach, level) = (invite_text(&new, &fp), reach_text(&new), invite::reach_level(&new));
        if let Some(r) = room {
            r.set_invite(text.clone());
        }
        log(crate::tr!("[conexão] a rede mudou: convite atualizado.", "[connection] the network changed: invite updated."));
        for (a, _, label) in new.iter().filter(|n| !current.iter().any(|c| c.0 == n.0)) {
            log(format!("  + {label}: {a}"));
        }
        for (a, _, label) in current.iter().filter(|c| !new.iter().any(|n| c.0 == n.0)) {
            log(format!("  - {label}: {a}"));
        }
        state::host(|h| {
            h.invite = Some(text);
            h.reach = reach;
            if h.reach_level != level {
                h.reach_level = level;
                h.blocked_tries = 0;
            }
        });
        current = new;
    }
}

/// Com "áudio do aplicativo": o som acompanha a janela transmitida (o jogo que o launcher abriu, ou outra
/// fonte escolhida durante a transmissão). Nunca termina.
async fn audio_follow(current_source: &Mutex<Source>, main: Option<(audio::MainSource, audio::CaptureSource)>) {
    let Some((main, mut current)) = main else { return std::future::pending().await };
    let mut failed = false;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let src = current_source.lock().unwrap().clone();
        // Janela fechada: mantém como está até a transmissão trocar de fonte.
        if matches!(&src, Source::Window { hwnd, .. } if sources::window_pid(*hwnd).is_none()) {
            continue;
        }
        let (m, before) = (main.clone(), current.clone());
        let r = tokio::task::spawn_blocking(move || {
            let (want, desc) = resolve_audio_sel(&audio::AudioSel::GameWindow, &src);
            (want != before).then(|| m.retarget(&want).map(|_| (want, desc)))
        })
        .await;
        match r {
            Ok(Some(Ok((want, desc)))) => {
                log(crate::tr!("Áudio: {desc}", "Audio: {desc}"));
                current = want;
                failed = false;
            }
            Ok(Some(Err(e))) if !failed => {
                log(crate::tr!("[áudio] não foi possível trocar o som: {e:#}", "[audio] could not switch the sound: {e:#}"));
                failed = true; // tenta de novo a cada segundo, sem repetir a mensagem
            }
            _ => {}
        }
    }
}

/// Acompanha o launcher transmitido e troca a fonte para o jogo (e de volta). Nunca termina.
async fn follow_game(current_source: &Mutex<Source>, cap_tx: &watch::Sender<Capture>, gfx: bool) {
    let mut seen_gen = u64::MAX;
    let mut st = crate::follow::State::default();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if !follow_enabled() {
            seen_gen = u64::MAX;
            if st.active() {
                st = crate::follow::State::default();
            }
            state::host(|h| h.follow = None);
            continue;
        }
        let gen = USER_SWITCH.load(Ordering::Relaxed);
        if gen != seen_gen {
            seen_gen = gen;
            let src = current_source.lock().unwrap().clone();
            st = tokio::task::spawn_blocking(move || crate::follow::State::new(&src)).await.unwrap_or_default();
        }
        if !st.active() {
            state::host(|h| h.follow = None);
            continue;
        }
        let (action, st2) = tokio::task::spawn_blocking(move || {
            let a = st.step();
            (a, st)
        })
        .await
        .unwrap_or((crate::follow::Action::None, crate::follow::State::default()));
        st = st2;
        match action {
            crate::follow::Action::None => {}
            crate::follow::Action::Note(m) => log(m),
            crate::follow::Action::Switch(src, msg) => match capture_for(&src, gfx) {
                Ok(c) => {
                    log(msg);
                    set_live_source(&src);
                    *current_source.lock().unwrap() = src;
                    let _ = cap_tx.send(c);
                }
                Err(e) => log(crate::tr!("[seguir o jogo] não deu para trocar: {e:#}", "[follow game] could not switch: {e:#}")),
            },
        }
        let cur = current_source.lock().unwrap().clone();
        let text = match (&cur, st.launcher_title()) {
            (Source::Window { title, .. }, Some(l)) if title != l => Some(crate::tr!(
                "🎮 Seguindo o jogo: transmitindo \"{title}\" (volta para \"{l}\" quando o jogo fechar)",
                "🎮 Following the game: streaming \"{title}\" (back to \"{l}\" when the game closes)"
            )),
            (_, Some(l)) => Some(crate::tr!(
                "🎮 Seguir o jogo: quando \"{l}\" abrir o jogo, a transmissão troca sozinha",
                "🎮 Follow game: when \"{l}\" opens the game, the stream switches by itself"
            )),
            _ => None,
        };
        state::host(|h| h.follow = text);
    }
}

/// O host quer ver a própria transmissão (prévia sem som). A interface liga/desliga a qualquer momento.
static PREVIEW: AtomicBool = AtomicBool::new(true);

pub fn set_preview(on: bool) {
    PREVIEW.store(on, Ordering::Relaxed);
}

pub fn preview_wanted() -> bool {
    PREVIEW.load(Ordering::Relaxed)
}

/// Mantém (ou fecha) a janela de prévia conforme `PREVIEW`. Nunca termina.
async fn preview_loop(vtx: broadcast::Sender<VideoChunk>) {
    loop {
        while !preview_wanted() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if let Err(e) = run_preview(&vtx).await {
            log(crate::tr!("[pré-visualização] {e:#}", "[preview] {e:#}"));
            set_preview(false);
        }
        state::host(|h| h.preview_open = false);
    }
}

/// Exibe o vídeo que sai do encoder (o mesmo recebido pelos espectadores) num mpv local, sem áudio.
async fn run_preview(vtx: &broadcast::Sender<VideoChunk>) -> Result<()> {
    let mpv = crate::viewer::find_mpv(None);
    let pipe = format!(r"\\.\pipe\gamestream-preview-{}", std::process::id());
    let mut child = Command::new(&mpv)
        .args(crate::viewer::mpv_args("preview", crate::i18n::t("GameStream - Pré-visualização (sem áudio)"), Some(&pipe)))
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| crate::tr!("não foi possível abrir o player ({})", "could not open the player ({})", mpv.display()))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut rx = vtx.subscribe();
    let mut waiting_keyframe = true;
    // Chat na janela de prévia: mostra as mensagens e permite responder (Enter) e reagir (1 a 6).
    let roster_rx = ROSTER.lock().unwrap().as_ref().map(|tx| tx.subscribe());
    let bridge = CHAT.lock().unwrap().as_ref().map(|tx| tx.subscribe()).map(|chat_rx| {
        let (osd_tx, osd_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let mut roster_rx = roster_rx;
        let send_members = {
            let osd_tx = osd_tx.clone();
            move || {
                let (list, avatars) = members_snapshot();
                let _ = osd_tx.send(crate::viewer::members_osd_cmd(&list, &avatars));
            }
        };
        send_members();
        // A pré-visualização mostra o mesmo ajuste de imagem que os espectadores veem.
        for c in image().mpv_cmds() {
            let _ = osd_tx.send(c);
        }
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<crate::viewer::OverlayEv>();
        let pipe = pipe.clone();
        tokio::spawn(async move {
            let ipc = tokio::spawn(crate::viewer::overlay_bridge(pipe, osd_rx, ev_tx));
            let mut chat_rx = chat_rx;
            loop {
                tokio::select! {
                    m = chat_rx.recv() => match m {
                        Ok(m) => { let _ = osd_tx.send(crate::viewer::osd_chat_cmd(&m)); }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                    r = async { match roster_rx.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => match r {
                        Ok(v) if v["t"] == "privacy" => {
                            let _ = osd_tx.send(crate::viewer::osd_privacy_cmd(v["on"] == true, ""));
                        }
                        Ok(v) if v["t"] == "image" => {
                            for c in control::Image::from_json(&v).mpv_cmds() {
                                let _ = osd_tx.send(c);
                            }
                        }
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => send_members(),
                        Err(broadcast::error::RecvError::Closed) => roster_rx = None,
                    },
                    e = ev_rx.recv() => match e {
                        Some(crate::viewer::OverlayEv::Chat(t)) => send_chat(&t),
                        Some(crate::viewer::OverlayEv::React(r)) => send_react(&r),
                        Some(crate::viewer::OverlayEv::Clip) => save_replay(),
                        Some(crate::viewer::OverlayEv::Close) => set_preview(false),
                        Some(crate::viewer::OverlayEv::Ping(x, y)) => send_ping(x, y),
                        Some(crate::viewer::OverlayEv::Draw(pts)) => send_draw(pts),
                        None => break,
                    },
                }
            }
            ipc.abort();
        })
    });
    state::host(|h| h.preview_open = true);
    log(crate::i18n::t("[pré-visualização] aberta (sem áudio)."));
    let mut write_failed = false;
    loop {
        tokio::select! {
            m = rx.recv() => match m {
                Ok(c) => {
                    let data = if waiting_keyframe {
                        let Some(off) = c.vps else { continue };
                        waiting_keyframe = false;
                        c.raw.slice(off..)
                    } else {
                        c.raw.clone()
                    };
                    if tokio::io::AsyncWriteExt::write_all(&mut stdin, &data).await.is_err() {
                        write_failed = true;
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => waiting_keyframe = true,
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = child.wait() => {
                // O usuário fechou a janela: entende como "não quero prévia".
                set_preview(false);
                break;
            }
            _ = async { while preview_wanted() { tokio::time::sleep(Duration::from_millis(200)).await; } } => break,
        }
    }
    // A escrita falha antes de `child.wait()` perceber que o usuário fechou a janela (no X).
    // Também conta como "não quero prévia": só reabre se a pessoa pedir pelo botão.
    if write_failed {
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        set_preview(false);
    }
    if let Some(b) = bridge {
        b.abort();
    }
    log(crate::i18n::t("[pré-visualização] fechada."));
    Ok(())
}

#[derive(Clone)]
pub struct HostOpts {
    pub port: u16,
    pub source: Source,
    /// Bitrate fixo, ou o teto quando `auto_bitrate`.
    pub bitrate_mbps: u32,
    pub auto_bitrate: bool,
    pub fps: u32,
    pub encoder: String,
    pub audio: bool,
    pub audio_device: audio::AudioSel,
    /// Microfone misturado ao áudio (None = desligado).
    pub mic: Option<String>,
    pub password: Option<String>,
    pub upnp: bool,
    /// Usar o servidor de encontro (código curto e conexão automática).
    pub room: bool,
    /// Sala de espera: cada espectador precisa ser aprovado antes de receber a transmissão.
    pub approval: bool,
    pub ffmpeg: String,
}

#[derive(Clone)]
pub(crate) struct VideoChunk {
    pub(crate) raw: Bytes,
    framed: Bytes,
    /// Posição de um VPS (início de keyframe) dentro do chunk, se houver.
    vps: Option<usize>,
    /// Quando o encoder produziu este trecho (para medir o atraso de cada espectador).
    pub(crate) at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Enc {
    Amf,
    Nvenc,
    Qsv,
    X265,
}

impl Enc {
    fn name(self) -> &'static str {
        match self {
            Enc::Amf => "AMD (hevc_amf)",
            Enc::Nvenc => "NVIDIA (hevc_nvenc)",
            Enc::Qsv => "Intel (hevc_qsv)",
            Enc::X265 => crate::i18n::t("CPU (libx265, desempenho reduzido)"),
        }
    }
}

struct Viewer {
    conn: quinn::Connection,
    /// Vezes em que o espectador ficou tão para trás que quadros foram descartados.
    lagged: Arc<AtomicU64>,
    /// Tempo (ms) em que o envio de vídeo ficou travado esperando a rede (buffer de envio cheio).
    stalled_ms: Arc<AtomicU64>,
    name: String,
    id: String,
    version: String,
    /// Recebendo a versão leve (720p30) por ter a conexão mais fraca que a dos outros.
    low: Arc<AtomicBool>,
    /// O próprio espectador pediu a versão leve ("economizar dados").
    low_req: Arc<AtomicBool>,
}

type Viewers = Arc<Mutex<HashMap<SocketAddr, Viewer>>>;

/// Pausas entre os quadros que saem do encoder: separa "o PC de quem transmite engasgou" de "a rede atrasou".
#[derive(Default)]
struct Pauses {
    last: Option<Instant>,
    list: std::collections::VecDeque<(Instant, u32)>,
}

impl Pauses {
    fn frame(&mut self, now: Instant) {
        if let Some(l) = self.last.replace(now) {
            let ms = now.duration_since(l).as_millis() as u32;
            if ms >= 30 {
                self.list.push_back((now, ms));
            }
        }
        while self.list.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(61)) {
            self.list.pop_front();
        }
    }

    /// Maior pausa (ms) nos últimos `win`, contando a que ainda não acabou.
    fn worst(&self, now: Instant, win: Duration) -> u32 {
        let open = self.last.map_or(0, |l| now.duration_since(l).as_millis() as u32);
        let past = self.list.iter().filter(|(t, _)| now.duration_since(*t) <= win).map(|(_, ms)| *ms).max().unwrap_or(0);
        past.max(if open >= 30 { open } else { 0 })
    }
}

static PAUSES: std::sync::LazyLock<Mutex<Pauses>> = std::sync::LazyLock::new(|| Mutex::new(Pauses::default()));

/// Versão leve: 1280x720 a 30 FPS (no máximo).
const LOW_W: u32 = 1280;
const LOW_H: u32 = 720;
const LOW_FPS: u32 = 30;
/// Bitrate da versão leve: começa em 3 Mbps e varia entre 1 e 6.
const LOW_START: u32 = 3;
const LOW_MIN: u32 = 1;
const LOW_MAX: u32 = 6;
/// A versão leve já está saindo do encoder (dá para trocar um espectador para ela).
static LOW_LIVE: AtomicBool = AtomicBool::new(false);

/// Alguém precisa da versão leve?
fn any_low(viewers: &Viewers) -> bool {
    viewers.lock().unwrap().values().any(|v| v.low.load(Ordering::Relaxed))
}

/// `low` = versão leve (720p30): com o Windows Graphics Capture a imagem já sai reduzida da captura
/// (na GPU); sem ele, reduz na CPU.
fn ffmpeg_args(o: &HostOpts, cap: &Capture, enc: Enc, cpu_copy: bool, bitrate: u32, test: bool, low: Option<bool>) -> Vec<String> {
    let br = format!("{bitrate}M");
    let buf = format!("{}k", bitrate * 1000 / 2);
    let fps = if low.is_some() { o.fps.min(LOW_FPS) } else { o.fps };
    if let Some(gfx) = low {
        let hm = cap.hmonitor.or_else(|| if cap.crop.is_none() { sources::hmonitor_for(cap.output_idx) } else { None });
        let target = match (gfx, cap.hwnd, hm) {
            (true, Some(h), _) => Some(format!("hwnd={h}")),
            (true, None, Some(hm)) => Some(format!("hmonitor={hm}")),
            _ => None,
        };
        let mut graph = match &target {
            Some(t) => format!("gfxcapture={t}:max_framerate={fps}:resize_mode=scale_aspect:width={LOW_W}:height={LOW_H}:capture_cursor=1"),
            None => {
                let mut g = format!("ddagrab=output_idx={}:framerate={fps}:draw_mouse=1", cap.output_idx);
                if let Some((x, y, w, h)) = cap.crop {
                    g.push_str(&format!(":offset_x={x}:offset_y={y}:video_size={w}x{h}"));
                }
                g.push_str(&format!(",hwdownload,format=bgra,scale=-2:{LOW_H}:flags=bilinear"));
                if enc == Enc::Qsv {
                    g.push_str(",format=nv12");
                }
                g
            }
        };
        if target.is_some() && cpu_copy {
            graph.push_str(if enc == Enc::Qsv { ",hwdownload,format=bgra,format=nv12" } else { ",hwdownload,format=bgra" });
        }
        return encoder_args(graph, enc, &br, &buf, fps, test);
    }
    let mut graph = if let Some(h) = cap.hwnd {
        // Captura nativa da janela: segue a janela, funciona coberta, e escala se ela mudar de tamanho.
        format!(
            "gfxcapture=hwnd={h}:max_framerate={}:resize_mode=scale_aspect:width=-2:height=-2:capture_cursor=1",
            o.fps
        )
    } else {
        let mut g = format!("ddagrab=output_idx={}:framerate={}:draw_mouse=1", cap.output_idx, o.fps);
        if let Some((x, y, w, h)) = cap.crop {
            g.push_str(&format!(":offset_x={x}:offset_y={y}:video_size={w}x{h}"));
        }
        g
    };
    if let (None, Some(hm)) = (cap.hwnd, cap.hmonitor) {
        // Monitor inteiro pelo Windows Graphics Capture (compatível com mais jogos em tela cheia).
        graph = format!("gfxcapture=hmonitor={hm}:max_framerate={}:capture_cursor=1:width=-2:height=-2", o.fps);
    }
    if cpu_copy {
        graph.push_str(if enc == Enc::Qsv { ",hwdownload,format=bgra,format=nv12" } else { ",hwdownload,format=bgra" });
    }
    encoder_args(graph, enc, &br, &buf, fps, test)
}

/// Modo do encoder da AMD: `true` = "lowlatency_high_quality" (mesmo atraso do outro e bem menos
/// quadriculado em movimento); `false` = "ultralowlatency", para placas em que o primeiro não funciona
/// ou não dá conta.
static AMF_HQ: AtomicBool = AtomicBool::new(true);
/// O modo de alta qualidade passou no teste desta placa (senão, nunca trocar para ele).
static AMF_HQ_OK: AtomicBool = AtomicBool::new(false);

fn encoder_args(graph: String, enc: Enc, br: &str, buf: &str, fps: u32, test: bool) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostdin", "-filter_complex", &graph]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let enc_args: &[&str] = match enc {
        Enc::Amf => &[
            "-c:v", "hevc_amf", "-usage",
            if AMF_HQ.load(Ordering::Relaxed) { "lowlatency_high_quality" } else { "ultralowlatency" },
            "-latency", "1", "-async_depth", "1",
            "-rc", "cbr", "-header_insertion_mode", "idr", "-forced_idr", "1",
        ],
        Enc::Nvenc => &[
            "-c:v", "hevc_nvenc", "-preset", "p1", "-tune", "ull", "-rc", "cbr", "-zerolatency", "1",
            "-delay", "0", "-bf", "0", "-forced-idr", "1", "-bsf:v", "dump_extra=freq=keyframe",
        ],
        Enc::Qsv => &[
            "-c:v", "hevc_qsv", "-preset", "veryfast", "-async_depth", "1", "-look_ahead", "0",
            "-forced_idr", "1", "-bsf:v", "dump_extra=freq=keyframe",
        ],
        Enc::X265 => &[
            "-c:v", "libx265", "-preset", "ultrafast", "-tune", "zerolatency",
            "-x265-params", "repeat-headers=1:bframes=0", "-pix_fmt", "yuv420p",
        ],
    };
    a.extend(enc_args.iter().map(|s| s.to_string()));
    let gop = fps.to_string(); // 1 keyframe por segundo: viewer novo / perda de pacote se recupera rápido
    a.extend(["-b:v", br, "-maxrate", br, "-bufsize", buf, "-g", &gop].iter().map(|s| s.to_string()));
    // Keyframe também por tempo: a captura de janela só gera frames quando a janela muda,
    // e quem entra no meio precisa de um keyframe para começar a ver.
    a.extend(["-force_key_frames", "expr:gte(t,n_forced*1)"].iter().map(|s| s.to_string()));
    if test {
        a.extend(["-frames:v", "3", "-f", "null", "-"].iter().map(|s| s.to_string()));
    } else {
        a.extend(["-f", "hevc", "-"].iter().map(|s| s.to_string()));
    }
    a
}

/// Testa cada combinação de encoder e escolhe a primeira que funciona nesta máquina.
async fn detect_encoder(o: &HostOpts, cap: &Capture) -> Result<(Enc, bool)> {
    let candidates: Vec<(Enc, bool)> = match o.encoder.as_str() {
        "amf" => vec![(Enc::Amf, false), (Enc::Amf, true)],
        "nvenc" => vec![(Enc::Nvenc, false), (Enc::Nvenc, true)],
        "qsv" => vec![(Enc::Qsv, true)],
        "cpu" => vec![(Enc::X265, true)],
        _ => vec![
            (Enc::Amf, false),
            (Enc::Nvenc, false),
            (Enc::Amf, true),
            (Enc::Nvenc, true),
            (Enc::Qsv, true),
            (Enc::X265, true),
        ],
    };
    if candidates.iter().any(|c| c.0 == Enc::Amf) {
        let ok = amf_hq_works(&o.ffmpeg, o.fps).await;
        AMF_HQ_OK.store(ok, Ordering::Relaxed);
        AMF_HQ.store(ok, Ordering::Relaxed);
    }
    for (enc, cpu_copy) in candidates {
        let fut = Command::new(&o.ffmpeg)
            .args(ffmpeg_args(o, cap, enc, cpu_copy, 10, true, None))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(true)
            .status();
        if let Ok(Ok(st)) = tokio::time::timeout(Duration::from_secs(10), fut).await {
            if st.success() {
                return Ok((enc, cpu_copy));
            }
        }
    }
    bail!(crate::i18n::t("nenhum encoder HEVC disponível. Verifique se o ffmpeg.exe está na pasta do GameStream."))
}

/// O modo de alta qualidade da AMD funciona nesta placa, com folga de pelo menos 2x para a transmissão?
/// Comprime 2 segundos de vídeo gerado (não depende da captura da tela).
async fn amf_hq_works(ffmpeg: &str, fps: u32) -> bool {
    let fut = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i"])
        .arg(format!("color=gray:s=1920x1080:r={fps},format=nv12"))
        .args(["-frames:v", &(fps * 2).to_string(), "-c:v", "hevc_amf", "-usage", "lowlatency_high_quality"])
        .args(["-latency", "1", "-async_depth", "1", "-rc", "cbr", "-b:v", "10M", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .status();
    // 1 s para os 2 s de vídeo, mais o tempo de abrir o FFmpeg e o driver.
    if !matches!(tokio::time::timeout(Duration::from_millis(1800), fut).await, Ok(Ok(st)) if st.success()) {
        return false;
    }
    // Placas antigas (ex.: RX 580) podem não conhecer o modo. O FFmpeg não avisa: segue no modo padrão da
    // placa, que não é de baixo atraso. Nesse caso o vídeo sai idêntico ao gerado sem pedir modo nenhum.
    let (hq, default) = tokio::join!(amf_sample_md5(ffmpeg, Some("lowlatency_high_quality")), amf_sample_md5(ffmpeg, None));
    matches!((hq, default), (Some(a), Some(b)) if a != b)
}

/// MD5 de um vídeo curto (sempre o mesmo) comprimido pela placa AMD no modo pedido.
async fn amf_sample_md5(ffmpeg: &str, usage: Option<&str>) -> Option<Vec<u8>> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i"])
        .arg("testsrc2=s=640x360:r=30,noise=alls=20:allf=t:all_seed=7,format=nv12")
        .args(["-frames:v", "60", "-c:v", "hevc_amf"]);
    if let Some(u) = usage {
        cmd.args(["-usage", u]);
    }
    cmd.args(["-latency", "1", "-async_depth", "1", "-rc", "cbr", "-b:v", "1M", "-maxrate", "1M", "-bufsize", "500k", "-g", "30", "-f", "md5", "-"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(4), cmd.output()).await.ok()?.ok()?;
    (out.status.success() && out.stdout.starts_with(b"MD5=")).then_some(out.stdout)
}

/// O FFmpeg recusou a placa NVIDIA porque o driver dela é antigo demais para ele?
fn is_old_driver_error(stderr: &str) -> bool {
    stderr.contains("does not support the required nvenc API version") || stderr.contains("minimum required Nvidia driver")
}

/// Testa só o encoder da NVIDIA, com uma imagem gerada (não depende da captura da tela).
async fn nvidia_driver_too_old(ffmpeg: &str) -> bool {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i", "color=black:s=640x360:r=30"])
        .args(["-frames:v", "3", "-c:v", "hevc_nvenc", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_secs(10), out).await {
        Ok(Ok(o)) => !o.status.success() && is_old_driver_error(&String::from_utf8_lossy(&o.stderr)),
        _ => false,
    }
}

/// Escolhe o encoder. Se a placa for NVIDIA com um driver que o FFmpeg normal não aceita (a série
/// GTX 10 parou no driver 580), usa o FFmpeg compatível, baixado só nesse caso. Quem já codifica direto
/// na placa não passa por aqui: continua com o FFmpeg de sempre.
async fn choose_encoder(o: &mut HostOpts, gfx: &mut bool, cap: &mut Capture) -> Result<(Enc, bool)> {
    let may_use_nvidia = matches!(o.encoder.as_str(), "auto" | "nvenc" | "");
    // Já precisou do compatível antes: vai direto para ele (se o driver continuar antigo).
    let known_old = may_use_nvidia
        && tokio::task::spawn_blocking(crate::updater::ffmpeg_compat_present).await?.is_some()
        && nvidia_driver_too_old(&o.ffmpeg).await;
    let mut normal = None;
    if !known_old {
        let found = detect_encoder(o, cap).await;
        if !may_use_nvidia || matches!(found, Ok((_, false))) || !nvidia_driver_too_old(&o.ffmpeg).await {
            if matches!(found, Ok((Enc::X265, _))) && o.encoder != "cpu" {
                state::host(|h| h.encoder_warn = Some(slow_encoder_text()));
            }
            return found;
        }
        normal = Some(found);
    }
    log(crate::i18n::t("[encoder] o driver da sua placa NVIDIA é antigo para o encoder normal; usando o compatível."));
    match tokio::task::spawn_blocking(crate::updater::ensure_ffmpeg_compat).await? {
        Ok(ffmpeg) => {
            let compat = HostOpts { ffmpeg, encoder: "nvenc".into(), ..o.clone() };
            let compat_gfx = has_gfxcapture(&compat.ffmpeg).await;
            let compat_cap = capture_for(&compat.source, compat_gfx)?;
            if let Ok(found) = detect_encoder(&compat, &compat_cap).await {
                o.ffmpeg = compat.ffmpeg;
                *gfx = compat_gfx;
                *cap = compat_cap;
                return Ok(found);
            }
            log(crate::i18n::t("[encoder] o encoder compatível também não funcionou nesta placa."));
        }
        Err(e) => log(crate::tr!("[encoder] não foi possível baixar o encoder compatível: {e:#}", "[encoder] could not download the compatible encoder: {e:#}")),
    }
    let normal = match normal {
        Some(n) => n,
        None => detect_encoder(o, cap).await,
    };
    if normal.is_ok() {
        state::host(|h| h.encoder_warn = Some(slow_encoder_text()));
    }
    normal
}

/// Aviso de que a placa de vídeo não está comprimindo a transmissão.
fn slow_encoder_text() -> String {
    crate::tr!(
        "Sua placa de vídeo não está sendo usada para comprimir a transmissão: a imagem pode travar para quem assiste. Atualize o driver dela ou use 30 FPS em Qualidade.",
        "Your graphics card is not being used to compress the stream: the picture may stutter for viewers. Update its driver or use 30 FPS in Quality."
    )
}

/// Transforma a escolha de áudio da interface numa fonte concreta (e uma descrição para o log).
fn resolve_audio(o: &HostOpts) -> (audio::CaptureSource, String) {
    resolve_audio_sel(&o.audio_device, &o.source)
}

pub fn resolve_audio_sel(sel: &audio::AudioSel, source: &Source) -> (audio::CaptureSource, String) {
    use audio::{AudioSel, CaptureSource};
    let except_discord = || match crate::procaudio::discord_root_pid() {
        Some(pid) => (CaptureSource::ProcessExcept(pid), crate::i18n::t("todo o áudio do sistema, exceto o Discord").to_string()),
        // Sem Discord aberto: tudo menos o próprio GameStream (não reenvia o que você está assistindo).
        None => (CaptureSource::ProcessExcept(std::process::id()), crate::i18n::t("todo o áudio do sistema (Discord não está em execução)").to_string()),
    };
    match sel {
        AudioSel::GameWindow => match source {
            Source::Window { hwnd, title } => match sources::window_pid(*hwnd) {
                // Sempre o programa dono da janela. Capturar a partir de quem o abriu (para pegar launcher e
                // jogo juntos) não funciona com a Steam: o Windows entrega só silêncio. Quando a
                // transmissão passa do launcher para o jogo, o som vai junto (`audio_follow`).
                Some(pid) if follow_enabled() => (
                    CaptureSource::ProcessOnly(pid),
                    crate::tr!("somente o áudio de \"{title}\" e do jogo que ele abrir", "only the audio of \"{title}\" and the game it opens"),
                ),
                Some(pid) => (CaptureSource::ProcessOnly(pid), crate::tr!("somente o áudio de \"{title}\"", "only the audio of \"{title}\"")),
                None => except_discord(),
            },
            Source::Monitor(_) => except_discord(),
        },
        AudioSel::AllExceptDiscord => except_discord(),
        AudioSel::App { pid, name } => {
            let pid = crate::procaudio::pid_by_exe(name).unwrap_or(*pid);
            (CaptureSource::ProcessOnly(pid), crate::tr!("somente o áudio de {name}", "only the audio of {name}"))
        }
        AudioSel::DefaultOutput => (CaptureSource::Output(None), crate::i18n::t("todo o áudio do sistema (inclui o Discord)").into()),
        AudioSel::Output(n) => (CaptureSource::Output(Some(n.clone())), crate::tr!("dispositivo de saída {n}", "output device {n}")),
        AudioSel::Input(n) => (CaptureSource::Input(n.clone()), crate::tr!("dispositivo de entrada {n}", "input device {n}")),
    }
}

/// Captura para uma fonte: janela com captura nativa (gfxcapture) quando disponível; senão, recorte.
fn capture_for(src: &Source, gfx: bool) -> Result<Capture> {
    match src {
        Source::Window { hwnd, .. } if gfx => {
            sources::resolve(src)?; // confere se a janela existe e não está minimizada
            Ok(Capture { output_idx: 0, crop: None, hwnd: Some(*hwnd), hmonitor: None })
        }
        _ => sources::resolve(src),
    }
}

fn source_desc(src: &Source) -> String {
    match src {
        Source::Monitor(i) => crate::tr!("monitor {}", "monitor {}", i + 1),
        Source::Window { title, .. } => crate::tr!("janela \"{title}\"", "window \"{title}\""),
    }
}

/// Troca a fonte (monitor ou janela) da transmissão em andamento, sem desconectar ninguém.
static SWITCH: std::sync::LazyLock<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Source>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

pub fn switch_source(src: Source) -> Result<()> {
    SWITCH
        .lock()
        .unwrap()
        .as_ref()
        .context(crate::i18n::t("nenhuma transmissão ativa"))?
        .send(src)
        .map_err(|_| anyhow::anyhow!("{}", crate::i18n::t("nenhuma transmissão ativa")))
}

/// O FFmpeg tem o filtro `gfxcapture` (Windows Graphics Capture)? Existe a partir do FFmpeg 8.
async fn has_gfxcapture(ffmpeg: &str) -> bool {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-h", "filter=gfxcapture"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .await;
    out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("gfxcapture AVOptions"))
}

/// O FFmpeg avisa quando cada quadro entra no encoder? (FFmpeg 6 ou mais novo)
async fn has_encoder_timing(ffmpeg: &str) -> bool {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-h", "full"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .await;
    out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("stats_enc_pre_fmt"))
}

/// Acha um VPS HEVC (NAL tipo 32) — o encoder sempre manda VPS/SPS/PPS antes de cada keyframe.
pub(crate) fn find_vps(b: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 3 < b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 && (b[i + 3] >> 1) & 0x3f == 32 {
            return Some(if i > 0 && b[i - 1] == 0 { i - 1 } else { i });
        }
        i += 1;
    }
    None
}

/// Acompanha a janela transmitida: se ela mudar de lugar, tamanho ou monitor, publica o novo recorte
/// (só depois que parar de mexer, para não reiniciar o encoder a cada pixel do arraste).
async fn track_window(source: &Mutex<Source>, cap_tx: &watch::Sender<Capture>, gfx: bool) {
    let mut pending: Option<Capture> = None;
    let mut warned = false;
    // Janela transmitida e o programa dela (para achar a janela nova se ele for aberto de novo).
    let mut known: Option<(isize, String)> = None;
    // A janela fechou: desde quando, e a última procura por uma janela nova do mesmo programa.
    let mut lost: Option<Instant> = None;
    let mut last_search = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let src = source.lock().unwrap().clone();
        let Source::Window { title, hwnd } = &src else {
            pending = None;
            if lost.take().is_some() {
                state::host(|h| h.source_lost = None);
            }
            continue;
        };
        let current = cap_tx.borrow().clone();
        if current.hwnd.is_some() {
            // A captura nativa já acompanha a janela sozinha; só falta saber se ela fechou.
            pending = None;
            if sources::window_alive(*hwnd) {
                if lost.take().is_some() {
                    state::host(|h| h.source_lost = None);
                }
                if known.as_ref().map(|(h, _)| *h) != Some(*hwnd) {
                    known = crate::activity::exe_of_window(*hwnd).map(|e| (*hwnd, e));
                }
                continue;
            }
            if lost.is_none() {
                lost = Some(Instant::now());
                log(crate::tr!(
                    "[janela] \"{title}\" fechou. A transmissão continua e volta sozinha se o programa abrir de novo; ou escolha outra fonte.",
                    "[window] \"{title}\" closed. The stream keeps going and comes back by itself if the program opens again; or pick another source."
                ));
                let t = title.clone();
                state::host(|h| h.source_lost = Some(t));
            }
            // O mesmo programa abriu uma janela nova (ex.: o jogo de novo): volta para ela.
            if let Some((_, exe)) = known.clone().filter(|_| last_search.elapsed() > Duration::from_secs(2)) {
                last_search = Instant::now();
                let found = tokio::task::spawn_blocking(move || {
                    sources::windows().into_iter().find(|w| {
                        crate::activity::exe_of_window(w.hwnd).as_deref() == Some(exe.as_str())
                            && sources::is_plain_window(w.hwnd)
                            && sources::client_size(w.hwnd).is_some_and(|(cw, ch)| cw >= 640 && ch >= 360)
                    })
                })
                .await
                .ok()
                .flatten();
                if let Some(w) = found {
                    let new_src = Source::Window { hwnd: w.hwnd, title: w.title.clone() };
                    if let Ok(c) = capture_for(&new_src, gfx) {
                        log(crate::tr!("[janela] \"{}\" abriu de novo: a transmissão voltou para ela.", "[window] \"{}\" opened again: the stream is back on it.", w.title));
                        set_live_source(&new_src);
                        *source.lock().unwrap() = new_src;
                        let _ = cap_tx.send(c);
                        lost = None;
                        state::host(|h| h.source_lost = None);
                    }
                }
            }
            continue;
        }
        match sources::resolve(&src) {
            Ok(c) if c != current => {
                warned = false;
                if pending.as_ref() == Some(&c) {
                    // Parou de mexer: aplica.
                    log(crate::tr!("[janela] \"{title}\" foi movida ou redimensionada; captura ajustada.", "[window] \"{title}\" was moved or resized; capture adjusted."));
                    let _ = cap_tx.send(c);
                    pending = None;
                } else {
                    pending = Some(c);
                }
            }
            Ok(_) => pending = None,
            Err(e) => {
                // Minimizada/fechada: mantém o último recorte e avisa uma vez.
                if !warned {
                    log(crate::tr!("[janela] {e:#}", "[window] {e:#}"));
                    warned = true;
                }
            }
        }
    }
}

/// Mantém o FFmpeg rodando; reinicia quando o bitrate (modo automático) ou o recorte da janela mudarem.
#[allow(clippy::too_many_arguments)]
async fn encoder_loop(
    o: &HostOpts,
    mut cap_rx: watch::Receiver<Capture>,
    enc: Enc,
    cpu_copy: bool,
    mut br_rx: watch::Receiver<u32>,
    vtx: broadcast::Sender<VideoChunk>,
    bytes_out: Arc<AtomicU64>,
    gfx: bool,
    viewers: Viewers,
) -> Result<()> {
    // Reinícios seguidos por falha de captura (o contador zera quando o encoder fica estável).
    let mut failures: u32 = 0;
    // Saiu do modo privacidade: volta a mandar a partir do próximo quadro-chave.
    let mut wait_key = false;
    // Captura alternativa (Windows Graphics Capture) adotada depois de falhas do ddagrab.
    let mut fallback: Option<Capture> = None;
    let mut tip_shown = false;
    // Encoder travado na qualidade mínima: quando foi reiniciado por isso e quantas vezes seguidas.
    let mut unstuck: Option<(Instant, u32)> = None;
    let timing = has_encoder_timing(&o.ffmpeg).await;
    loop {
        // Ninguém assistindo (nem a pré-visualização aberta): pausa a codificação para poupar a placa
        // de vídeo; volta assim que alguém entra (ele recebe a imagem a partir do primeiro keyframe).
        if !encoder_needed(&viewers) {
            log(crate::i18n::t("[encoder] ninguém assistindo: codificação pausada (economiza a placa de vídeo)."));
            state::host(|h| h.paused = true);
            while !encoder_needed(&viewers) {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            state::host(|h| h.paused = false);
            log(crate::i18n::t("[encoder] codificação retomada."));
        }
        let br = *br_rx.borrow_and_update();
        let cap = fallback.clone().unwrap_or_else(|| cap_rx.borrow_and_update().clone());
        let started = Instant::now();
        let mut args = ffmpeg_args(o, &cap, enc, cpu_copy, br, false, None);
        if timing {
            // Uma linha quando cada quadro entra no encoder (para medir quanto a compressão demora).
            let out = args.len() - 3; // antes de "-f hevc -"
            args.splice(out..out, ["-stats_enc_pre", "pipe:2", "-stats_enc_pre_fmt", "gs-in {n}"].map(String::from));
        }
        *crate::sync::ENCODER.lock().unwrap() = Default::default();
        let mut frames = crate::sync::FrameCounter::default();
        let mut child = Command::new(&o.ffmpeg)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(true)
            .spawn()
            .context(crate::i18n::t("não foi possível iniciar o ffmpeg.exe"))?;
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if let Some(n) = l.strip_prefix("gs-in ") {
                    if let Ok(n) = n.trim().parse() {
                        crate::sync::ENCODER.lock().unwrap().entered(n, Instant::now());
                    }
                    continue;
                }
                log(format!("[ffmpeg] {l}"));
            }
        });
        // Reinício por travamento: no máximo a cada 10 s, e cada vez mais espaçado se não resolver
        // (ex.: uma tela que o encoder realmente comprime assim).
        let unstick_after = unstuck.map(|(at, n)| at + Duration::from_secs((10u64 << n.min(4)).min(120)));
        let mut watch = crate::hevcqp::StuckWatch::new(br);
        // Termina quando o FFmpeg para de enviar vídeo (None) ou trava na qualidade mínima (Some(Mbps)).
        let read = async {
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = stdout.read(&mut buf).await?;
                if n == 0 {
                    return anyhow::Ok(None);
                }
                if let Some(mbps) = watch.feed(&buf[..n]) {
                    if unstick_after.is_none_or(|t| Instant::now() >= t) {
                        return Ok(Some(mbps));
                    }
                }
                bytes_out.fetch_add(n as u64, Ordering::Relaxed);
                PAUSES.lock().unwrap().frame(Instant::now());
                crate::sync::ENCODER.lock().unwrap().left(frames.count(&buf[..n]), Instant::now());
                let mut raw = Bytes::copy_from_slice(&buf[..n]);
                // Modo privacidade: nada da tela sai do PC (nem para a gravação).
                if privacy() {
                    wait_key = true;
                    continue;
                }
                if wait_key {
                    let Some(off) = find_vps(&raw) else { continue };
                    raw = raw.slice(off..);
                    wait_key = false;
                }
                let _ = vtx.send(VideoChunk { vps: find_vps(&raw), framed: Bytes::from(net::frame(&raw)), raw, at: Instant::now() });
            }
        };
        tokio::select! {
            r = read => {
                let stuck = r?;
                let _ = child.kill().await;
                if let Some(mbps) = stuck {
                    let n = match unstuck {
                        Some((at, n)) if at.elapsed() < Duration::from_secs(300) => n + 1,
                        _ => 0,
                    };
                    // Voltou a travar logo: tenta o outro modo do encoder da AMD.
                    if enc == Enc::Amf && AMF_HQ_OK.load(Ordering::Relaxed) && unstuck.is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(60)) {
                        AMF_HQ.fetch_xor(true, Ordering::Relaxed);
                    }
                    unstuck = Some((Instant::now(), n));
                    log(crate::tr!(
                        "[encoder] a placa de vídeo travou na qualidade mínima ({mbps:.1} de {br} Mbps); reiniciando o encoder.",
                        "[encoder] the graphics card got stuck at minimum quality ({mbps:.1} of {br} Mbps); restarting the encoder."
                    ));
                    continue;
                }
                // O Windows interrompe a captura quando um jogo entra/sai de tela cheia exclusiva ou muda a
                // resolução (DXGI_ERROR_ACCESS_LOST). Reinicia o encoder sem derrubar os espectadores; eles
                // retomam no próximo keyframe. Nunca desiste: a transmissão só termina quando o usuário parar.
                if started.elapsed() > Duration::from_secs(30) {
                    failures = 0;
                }
                failures += 1;
                log(crate::tr!(
                    "[encoder] captura interrompida (o jogo pode ter mudado de modo de tela); reiniciando (tentativa {})...",
                    "[encoder] capture interrupted (the game may have changed display mode); restarting (attempt {})...",
                    failures
                ));
                // Com alguns jogos em tela cheia exclusiva (e overlays como o RivaTuner) o Desktop Duplication
                // (ddagrab) falha sempre; troca a captura do monitor para o Windows Graphics Capture.
                // Se o Windows Graphics Capture também falhar seguidamente, alterna de volta (e assim por diante).
                let whole_monitor = cap.hwnd.is_none() && cap.crop.is_none();
                if gfx && whole_monitor && failures >= 2 && (failures - 2) % 3 == 0 {
                    if fallback.is_some() {
                        fallback = None;
                        log(crate::i18n::t("[encoder] Captura do monitor voltou para o Desktop Duplication."));
                    } else if let Some(hm) = sources::hmonitor_for(cap.output_idx) {
                        fallback = Some(Capture { hmonitor: Some(hm), ..cap.clone() });
                        log(crate::i18n::t("[encoder] Captura do monitor trocada para Windows Graphics Capture (compatível com mais jogos)."));
                    }
                }
                if failures == 3 && !tip_shown {
                    tip_shown = true;
                    log(crate::i18n::t("Dica: se a imagem continuar falhando, coloque o jogo em \"Tela cheia em janela\" (sem bordas) ou transmita a \"Janela específica\" do jogo."));
                }
                let wait = Duration::from_millis((500 * failures as u64).min(5000));
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = cap_rx.changed() => { fallback = None; failures = 0; }
                }
            }
            _ = br_rx.changed() => {
                let _ = child.kill().await;
            }
            _ = idle_for(&viewers, Duration::from_secs(3)) => {
                let _ = child.kill().await;
            }
            _ = cap_rx.changed() => {
                let _ = child.kill().await;
                // Fonte nova escolhida pelo usuário: volta ao método de captura normal.
                fallback = None;
                failures = 0;
            }
        }
    }
}

/// Encoder da versão leve (720p30): só roda enquanto algum espectador precisa dela.
#[allow(clippy::too_many_arguments)]
async fn low_encoder_loop(
    o: &HostOpts,
    mut cap_rx: watch::Receiver<Capture>,
    enc: Enc,
    cpu_copy: bool,
    gfx: bool,
    mut br_rx: watch::Receiver<u32>,
    vtx: broadcast::Sender<VideoChunk>,
    bytes_out: Arc<AtomicU64>,
    viewers: Viewers,
) -> Result<()> {
    loop {
        while !any_low(&viewers) {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let br = *br_rx.borrow_and_update();
        let cap = cap_rx.borrow_and_update().clone();
        state::host(|h| {
            h.low_active = true;
            h.low_bitrate = br;
        });
        let mut child = Command::new(&o.ffmpeg)
            .args(ffmpeg_args(o, &cap, enc, cpu_copy, br, false, Some(gfx)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(true)
            .spawn()
            .context(crate::i18n::t("não foi possível iniciar o ffmpeg.exe"))?;
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                log(format!("[ffmpeg leve] {l}"));
            }
        });
        let read = async {
            let mut buf = vec![0u8; 1 << 20];
            let mut wait_key = true;
            loop {
                let n = stdout.read(&mut buf).await?;
                if n == 0 {
                    return anyhow::Ok(());
                }
                bytes_out.fetch_add(n as u64, Ordering::Relaxed);
                let mut raw = Bytes::copy_from_slice(&buf[..n]);
                if privacy() {
                    wait_key = true;
                    continue;
                }
                if wait_key {
                    let Some(off) = find_vps(&raw) else { continue };
                    raw = raw.slice(off..);
                    wait_key = false;
                    LOW_LIVE.store(true, Ordering::Relaxed);
                }
                let _ = vtx.send(VideoChunk { vps: find_vps(&raw), framed: Bytes::from(net::frame(&raw)), raw, at: Instant::now() });
            }
        };
        // Ninguém mais na versão leve há 15 s: desliga o segundo encoder.
        let idle = async {
            let mut since: Option<Instant> = None;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if any_low(&viewers) {
                    since = None;
                } else if since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(15) {
                    return;
                }
            }
        };
        let mut stop = false;
        tokio::select! {
            r = read => {
                if let Err(e) = r {
                    log(crate::tr!("[versão leve] {e:#}", "[light version] {e:#}"));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            _ = br_rx.changed() => {}
            _ = cap_rx.changed() => {}
            _ = idle => stop = true,
        }
        let _ = child.kill().await;
        if stop {
            LOW_LIVE.store(false, Ordering::Relaxed);
            state::host(|h| h.low_active = false);
            log(crate::i18n::t("[qualidade] ninguém mais precisa da versão leve: segundo encoder desligado."));
        }
    }
}

/// O encoder precisa rodar? (há espectadores ou a pré-visualização está aberta)
fn encoder_needed(viewers: &Viewers) -> bool {
    !viewers.lock().unwrap().is_empty() || preview_wanted() || crate::record::recording()
}

/// Termina quando ninguém precisa do encoder há `dur` (evita parar/religar quando alguém só reconecta).
async fn idle_for(viewers: &Viewers, dur: Duration) {
    let mut since: Option<Instant> = None;
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if encoder_needed(viewers) {
            since = None;
        } else if since.get_or_insert_with(Instant::now).elapsed() >= dur {
            return;
        }
    }
}

/// Situação de cada espectador para a versão leve.
#[derive(Default)]
struct ViewerQuality {
    /// Medição anterior: (pacotes perdidos, enviados, descartes, ms travado).
    prev: Option<(u64, u64, u64, u64)>,
    /// Desde quando está sem problemas.
    clean_since: Option<Instant>,
    /// Quantas vezes já foi para a versão leve nesta transmissão (cada volta espera mais).
    demotions: u32,
    demoted_at: Option<Instant>,
}

/// Controle de qualidade, a cada 2 s:
///  * quando só alguns espectadores sofrem (perda alta, atraso), eles passam para a versão leve
///    (720p30) e os outros continuam na qualidade normal;
///  * quando todos sofrem (ou só há um), o bitrate de todos cai 30% (modo automático), e sobe 15%
///    depois de um tempo estável, até o teto;
///  * quem está na versão leve volta para a normal depois de alguns minutos estável.
async fn bitrate_controller(start: u32, ceiling: u32, auto: bool, br_tx: watch::Sender<u32>, low_tx: watch::Sender<u32>, viewers: Viewers) {
    let mut cur = start;
    let mut last_change = Instant::now();
    let mut clean_since = Instant::now();
    // Bitrate em que a conexão não deu conta da última vez: chegar perto dele de novo exige mais tempo estável.
    let mut trouble_at: Option<u32> = None;
    let mut low_cur = LOW_START;
    let mut low_last_change = Instant::now();
    let mut low_clean_since = Instant::now();
    let mut q: HashMap<SocketAddr, ViewerQuality> = HashMap::new();
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        // (endereço, nome, está na leve, motivo do problema)
        let mut rows: Vec<(SocketAddr, String, bool, Option<String>)> = Vec::new();
        {
            let v = viewers.lock().unwrap();
            q.retain(|a, _| v.contains_key(a));
            for (addr, vw) in v.iter() {
                let s = vw.conn.stats();
                let now = (s.path.lost_packets, s.path.sent_packets, vw.lagged.load(Ordering::Relaxed), vw.stalled_ms.load(Ordering::Relaxed));
                let e = q.entry(*addr).or_default();
                let (pl, ps, plg, pst) = e.prev.unwrap_or(now);
                let (dl, ds) = (now.0 - pl, now.1 - ps);
                // Só conta congestionamento de verdade: o espectador ficou para trás (quadros
                // descartados ou envio travado por mais de 15% do tempo) ou a perda é alta. Uma perda
                // pequena e constante não melhora baixando o bitrate: os pacotes são reenviados e o BBR
                // mantém a taxa.
                let bad = if now.2 > plg {
                    Some(crate::tr!("{} com atraso no recebimento", "{} is lagging behind", vw.name))
                } else if now.3 - pst > 300 {
                    Some(crate::tr!("{} não está recebendo na velocidade enviada", "{} cannot keep up with the sending rate", vw.name))
                } else if ds > 200 && dl * 100 > ds * 10 {
                    Some(crate::tr!("{} com {:.1}% de perda de pacotes", "{} has {:.1}% packet loss", vw.name, dl as f64 * 100.0 / ds as f64))
                } else {
                    None
                };
                e.prev = Some(now);
                if bad.is_some() {
                    e.clean_since = None;
                } else if e.clean_since.is_none() {
                    e.clean_since = Some(Instant::now());
                }
                // Quem pediu a versão leve fica nela (não entra nas contas de subir/descer).
                if vw.low_req.load(Ordering::Relaxed) {
                    continue;
                }
                rows.push((*addr, vw.name.clone(), vw.low.load(Ordering::Relaxed), bad));
            }
        }
        let set_low = |addr: &SocketAddr, on: bool, br: u32| {
            if let Some(vw) = viewers.lock().unwrap().get(addr) {
                vw.low.store(on, Ordering::Relaxed);
                vw.conn.set_send_window(net::send_window_for(if on { LOW_MAX } else { br }));
            }
        };
        let main: Vec<&(SocketAddr, String, bool, Option<String>)> = rows.iter().filter(|r| !r.2).collect();
        let lows: Vec<&(SocketAddr, String, bool, Option<String>)> = rows.iter().filter(|r| r.2).collect();
        let bad_main: Vec<&&(SocketAddr, String, bool, Option<String>)> = main.iter().filter(|r| r.3.is_some()).collect();

        // Todos foram para a versão leve (ou só sobrou quem está nela): voltam para a normal, que se
        // ajusta sozinha a eles.
        if main.is_empty() && !lows.is_empty() {
            for r in &lows {
                set_low(&r.0, false, cur);
            }
            log(crate::i18n::t("[qualidade] só sobrou quem estava na versão leve: todos de volta à qualidade normal (o bitrate se ajusta a eles)."));
            continue;
        }

        let mut reduce_all: Option<String> = None;
        if !bad_main.is_empty() {
            if main.len() >= 2 && bad_main.len() < main.len() {
                // Só alguns sofrem: eles vão para a versão leve; os outros não perdem qualidade.
                for r in &bad_main {
                    set_low(&r.0, true, cur);
                    let e = q.entry(r.0).or_default();
                    e.demotions += 1;
                    e.demoted_at = Some(Instant::now());
                    e.clean_since = None;
                    log(crate::tr!(
                        "[qualidade] {}: recebendo a versão leve (720p, 30 FPS); os outros continuam em {cur} Mbps",
                        "[quality] {}: now receiving the light version (720p, 30 FPS); the others stay at {cur} Mbps",
                        r.3.as_deref().unwrap_or(&r.1)
                    ));
                }
                clean_since = Instant::now();
            } else {
                reduce_all = bad_main[0].3.clone();
            }
        }

        // Bitrate de todos (modo automático).
        if let Some(why) = reduce_all {
            clean_since = Instant::now();
            if auto && last_change.elapsed() >= Duration::from_secs(4) && cur > MIN_BITRATE {
                trouble_at = Some(cur);
                cur = (cur * 7 / 10).max(MIN_BITRATE);
                log(crate::tr!("[auto] {why}: bitrate reduzido para {cur} Mbps", "[auto] {why}: bitrate lowered to {cur} Mbps"));
                let _ = br_tx.send(cur);
                last_change = Instant::now();
            }
        } else if auto && !main.is_empty() && cur < ceiling && {
            let next = (cur * 115 / 100).max(cur + 1).min(ceiling);
            // Longe do ponto onde houve problema: sobe a cada 10 s estáveis; perto dele, só após 60 s.
            let wait = if trouble_at.is_some_and(|t| next * 100 > t * 85) { 60 } else { 10 };
            clean_since.elapsed() >= Duration::from_secs(wait) && last_change.elapsed() >= Duration::from_secs(10)
        } {
            cur = (cur * 115 / 100).max(cur + 1).min(ceiling);
            if trouble_at.is_some_and(|t| cur >= t) {
                trouble_at = None; // passou do ponto antigo sem problemas: a conexão melhorou
            }
            log(crate::tr!("[auto] conexão estável: bitrate aumentado para {cur} Mbps", "[auto] stable connection: bitrate raised to {cur} Mbps"));
            let _ = br_tx.send(cur);
            last_change = Instant::now();
            clean_since = Instant::now();
        }

        // Versão leve: ajusta o bitrate dela a quem está nela e devolve quem ficou estável.
        let lows: Vec<&(SocketAddr, String, bool, Option<String>)> = rows.iter().filter(|r| r.2).collect();
        if !lows.is_empty() {
            if let Some(why) = lows.iter().find_map(|r| r.3.clone()) {
                low_clean_since = Instant::now();
                if low_last_change.elapsed() >= Duration::from_secs(4) && low_cur > LOW_MIN {
                    low_cur = (low_cur * 7 / 10).max(LOW_MIN);
                    log(crate::tr!("[qualidade] {why}: versão leve reduzida para {low_cur} Mbps", "[quality] {why}: light version lowered to {low_cur} Mbps"));
                    let _ = low_tx.send(low_cur);
                    low_last_change = Instant::now();
                }
            } else if low_cur < LOW_MAX.min(cur) && low_clean_since.elapsed() >= Duration::from_secs(10) && low_last_change.elapsed() >= Duration::from_secs(10) {
                low_cur = (low_cur * 115 / 100).max(low_cur + 1).min(LOW_MAX.min(cur));
                let _ = low_tx.send(low_cur);
                low_last_change = Instant::now();
                low_clean_since = Instant::now();
            }
            for r in &lows {
                let e = q.entry(r.0).or_default();
                // Volta para a normal depois de 3 min estável (6, 12... se já caiu antes).
                let need = Duration::from_secs(180 * (1u64 << e.demotions.saturating_sub(1).min(3)));
                if e.clean_since.is_some_and(|t| t.elapsed() >= need) {
                    set_low(&r.0, false, cur);
                    e.clean_since = None;
                    log(crate::tr!("[qualidade] {}: conexão estável, de volta à qualidade normal", "[quality] {}: stable connection, back to normal quality", r.1));
                }
            }
        } else {
            low_cur = LOW_START;
            if *low_tx.borrow() != LOW_START {
                let _ = low_tx.send(LOW_START);
            }
        }
        state::host(|h| h.low_bitrate = low_cur);

        if state::host(|h| std::mem::replace(&mut h.bitrate, cur)) != cur {
            for vw in viewers.lock().unwrap().values() {
                if !vw.low.load(Ordering::Relaxed) {
                    vw.conn.set_send_window(net::send_window_for(cur));
                }
            }
        }
    }
}

pub async fn run(o: HostOpts, stop: impl Future<Output = ()>) -> Result<()> {
    state::host(|h| *h = state::HostStatus::default());
    let r = run_inner(o, stop).await;
    let error = r.as_ref().err().map(|e| format!("{e:#}"));
    if let Some(e) = &error {
        log(crate::tr!("Erro: {e}", "Error: {e}"));
    }
    state::host(|h| *h = state::HostStatus { error, ..Default::default() });
    log(crate::i18n::t("Transmissão encerrada."));
    r
}

async fn run_inner(mut o: HostOpts, stop: impl Future<Output = ()>) -> Result<()> {
    if o.ffmpeg == "ffmpeg" {
        // Usa o ffmpeg.exe da pasta do GameStream ou do PATH; se não houver, faz o download (uma única vez).
        o.ffmpeg = tokio::task::spawn_blocking(crate::updater::ensure_ffmpeg).await??;
    }
    // A pré-visualização usa o player (mpv): baixa na primeira vez, sem impedir a transmissão.
    if !crate::updater::mpv_present() && std::env::var("GAMESTREAM_MPV_ARGS").is_err() {
        if let Ok(Err(e)) = tokio::task::spawn_blocking(crate::updater::ensure_mpv).await {
            log(crate::tr!("[player] {e:#} (a pré-visualização fica indisponível)", "[player] {e:#} (preview unavailable)"));
        }
    }
    let mut gfx = has_gfxcapture(&o.ffmpeg).await;
    let mut cap = capture_for(&o.source, gfx)?;
    if let Source::Window { .. } = &o.source {
        if gfx {
            log(crate::i18n::t("Captura nativa de janela ativa (Windows Graphics Capture)."));
        } else {
            log(crate::i18n::t("Esta versão do FFmpeg não oferece captura nativa de janela; usando recorte da tela. Atualize o ffmpeg.exe."));
        }
    }
    log(crate::i18n::t("Detectando encoder de vídeo..."));
    let (enc, cpu_copy) = choose_encoder(&mut o, &mut gfx, &mut cap).await?;
    // O automático já começa no teto: se a conexão não der conta, ele baixa em poucos segundos.
    let start_br = o.bitrate_mbps;
    let src_desc = match &o.source {
        Source::Monitor(i) => crate::tr!("monitor {}", "monitor {}", i + 1),
        Source::Window { title, .. } => crate::tr!("janela \"{title}\"", "window \"{title}\""),
    };
    log(format!(
        "Encoder: {}{} | {} | {} fps | bitrate {}",
        enc.name(),
        if cpu_copy { crate::i18n::t(" (cópia via CPU)") } else { crate::i18n::t(" (zero-copy na GPU)") },
        src_desc,
        o.fps,
        if o.auto_bitrate { crate::tr!("automático (até {} Mbps)", "automatic (up to {} Mbps)", o.bitrate_mbps) } else { format!("{} Mbps", o.bitrate_mbps) }
    ));
    state::host(|h| {
        h.encoder = enc.name().into();
        h.bitrate = start_br;
    });

    let (vtx, _) = broadcast::channel::<VideoChunk>(2048);
    let (atx, _) = broadcast::channel::<Bytes>(1024);
    // Cópia do áudio em PCM para gravação e replay.
    let (pcm_tx, _) = broadcast::channel::<Bytes>(1024);
    *crate::audio::PCM_TAP.lock().unwrap() = Some(pcm_tx.clone());
    PRIVACY.store(false, Ordering::Relaxed);
    crate::audio::MUTE.store(false, Ordering::Relaxed);

    let mut _audio_handle = None;
    let mut audio_main = None;
    let audio_fmt = if !o.audio {
        None
    } else {
        let (src, desc) = resolve_audio(&o);
        let mic = o.mic.clone().map(|d| (d, 1.0));
        let started = match audio::start_capture(atx.clone(), src.clone(), mic.clone(), true) {
            Ok(v) => {
                if matches!(o.audio_device, audio::AudioSel::GameWindow) {
                    audio_main = Some((v.0.main_source(), src));
                }
                Ok(v)
            }
            Err(e) => {
                // Captura por processo indisponível (Windows antigo?): cai para o som do PC todo.
                log(crate::tr!("Áudio: captura por aplicativo indisponível ({e:#}); usando todo o áudio do sistema.", "Audio: per-application capture unavailable ({e:#}); using all system audio."));
                audio::start_capture(atx.clone(), audio::CaptureSource::Output(None), mic, true)
            }
        };
        match started {
            Ok((h, rate, ch)) => {
                log(crate::tr!("Áudio: {desc}{}", "Audio: {desc}{}", if o.mic.is_some() { crate::i18n::t(" + microfone") } else { "" }));
                _audio_handle = Some(h);
                Some((rate, ch))
            }
            Err(e) => {
                log(crate::tr!("Áudio desativado: {e:#}", "Audio disabled: {e:#}"));
                None
            }
        }
    };

    // Rede: identidade fixa + endpoint dual-stack (IPv4 e IPv6).
    let id = net::load_identity()?;
    let (ep, punch_sock) = net::server_endpoint(o.port, &id)?;
    let (punch_tx, mut punch_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<SocketAddr>>();
    *PUNCH.lock().unwrap() = Some(punch_tx.clone());
    let code = net::security_code(&id.fingerprint);
    log(crate::tr!("Código de segurança deste host: {code}", "This host's security code: {code}"));
    state::host(|h| h.security_code = code);

    let mut router_addr: Option<invite::Addr> = None;
    let mut mapping = None;
    let mut cgnat = false;
    if o.upnp {
        log(crate::i18n::t("Solicitando abertura de porta ao roteador (UPnP)..."));
        match tokio::time::timeout(Duration::from_secs(8), invite::map_port(o.port)).await {
            Ok(Ok((m, ext))) => {
                if invite::is_public_v4(ext) {
                    log(crate::tr!("UPnP: porta UDP {} aberta no roteador.", "UPnP: UDP port {} opened on the router.", o.port));
                    router_addr = Some((
                        SocketAddr::new(ext, o.port),
                        invite::AddrKind::PublicV4,
                        crate::i18n::t("IPv4 público (porta aberta via UPnP)").into(),
                    ));
                } else {
                    cgnat = true;
                    log(crate::tr!("UPnP: porta aberta, porém o roteador está atrás de CGNAT da operadora (IP externo {ext}): abrir porta não resolve.",
                         "UPnP: port opened, but the router is behind the ISP's CGNAT (external IP {ext}): opening a port does not help."
                    ));
                }
                mapping = Some(m);
            }
            Ok(Err(e)) => log(crate::tr!("UPnP indisponível: {e:#}", "UPnP unavailable: {e:#}")),
            Err(_) => log(crate::i18n::t("UPnP indisponível: o roteador não respondeu")),
        }
    }
    // Endereço público sem porta aberta: com ele, a maioria dos amigos entra mesmo sem UPnP, IPv6 ou VPN.
    let found = punch_sock.discover(STUN_LIMIT).await;
    let direct = invite::direct_addr(&found);
    if direct.is_some() {
        log(crate::i18n::t("Conexão direta disponível: a maioria dos amigos consegue entrar sem abrir porta no roteador."));
    } else if found.varies {
        log(crate::i18n::t("Conexão direta indisponível: o seu roteador (ou a operadora) usa uma porta diferente para cada destino."));
    } else {
        log(crate::i18n::t("Conexão direta indisponível: não foi possível descobrir o endereço público desta internet."));
    }
    let addrs = invite::collect(router_addr.iter().chain(&direct), invite::local_addrs(o.port));
    let invite_code = invite_text(&addrs, &id.fingerprint);
    let reach = reach_text(&addrs);
    // Quem consegue assistir (para avisar e explicar como liberar para todos).
    let reach_level = invite::reach_level(&addrs);
    match reach_level {
        1 => log(crate::i18n::t("Atenção: só quem tem IPv6 consegue te assistir agora (sem IPv4 aberto). Veja \"Quem consegue te assistir\" para liberar para todos.")),
        2 => log(crate::i18n::t("Atenção: só quem está na mesma VPN (Tailscale) consegue te assistir.")),
        3 => log(crate::i18n::t("Atenção: só quem está na sua rede local consegue te assistir.")),
        _ => {}
    }
    let gateway = invite::default_gateway().map(|g| g.to_string());
    state::host(|h| {
        h.reach_level = reach_level;
        h.gateway = gateway.clone();
        h.cgnat = cgnat;
        h.blocked_tries = 0;
    });
    log(crate::tr!("Transmitindo na porta UDP {}. Convite:\n{invite_code}", "Streaming on UDP port {}. Invite:\n{invite_code}", o.port));
    for r in &reach {
        log(format!("  {r}"));
    }
    // Sala no servidor de encontro: código curto e conexão automática (sem código de resposta).
    let room_code = crate::room::code_from_fp(&id.fingerprint);
    let _room = match (o.room, crate::room::server()) {
        (true, Some(server)) => {
            log(crate::tr!(
                "Código da sala: {}",
                "Room code: {}",
                crate::room::display(&room_code)
            ));
            Some(crate::room::start_host(server, room_code.clone(), invite_code.clone(), crate::room::load_secret(), punch_tx.clone()))
        }
        _ => None,
    };
    state::host(|h| {
        h.invite = Some(invite_code);
        h.reach = reach;
        h.room = _room.as_ref().map(|_| crate::room::display(&room_code));
    });

    let viewers: Viewers = Arc::new(Mutex::new(HashMap::new()));
    let bytes_out = Arc::new(AtomicU64::new(0));
    let (br_tx, br_rx) = watch::channel(start_br);
    let (low_br_tx, low_br_rx) = watch::channel(LOW_START);
    let (vtx_low, _) = broadcast::channel::<VideoChunk>(1024);
    LOW_LIVE.store(false, Ordering::Relaxed);

    let (chat_tx, _) = broadcast::channel::<ChatMsg>(256);
    *CHAT.lock().unwrap() = Some(chat_tx.clone());
    let (roster_tx, _) = broadcast::channel::<serde_json::Value>(64);
    *ROSTER.lock().unwrap() = Some(roster_tx);
    let my_avatar = crate::avatar::load();
    *MEMBERS.lock().unwrap() = vec![MemberEntry {
        m: state::Member { id: "h".into(), name: crate::settings::nick(), host: true },
        avatar: my_avatar.clone(),
    }];
    state::host(|h| {
        h.avatars.clear();
        if let Some(a) = &my_avatar {
            h.avatars.insert("h".into(), a.clone());
        }
    });
    // Guarda o chat para a interface do transmissor.
    let chat_log = {
        let mut rx = chat_tx.subscribe();
        async move {
            loop {
                match rx.recv().await {
                    Ok(m) if m.ping.is_some() || m.draw.is_some() => {} // apontar/desenhar não entram no histórico do chat
                    Ok(m) => {
                        if !m.react && m.id != "h" {
                            crate::sounds::play(crate::sounds::Sound::Chat);
                        }
                        state::host(|h| state::push_chat(&mut h.chat, m));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        }
    };

    let (cap_tx, cap_rx) = watch::channel(cap.clone());
    let current_source = Mutex::new(o.source.clone());
    set_live_source(&o.source);
    *PAUSES.lock().unwrap() = Pauses::default();
    let tracker = track_window(&current_source, &cap_tx, gfx);
    let follower = follow_game(&current_source, &cap_tx, gfx);
    let audio_follower = audio_follow(&current_source, audio_main);
    // Troca de monitor/janela durante a transmissão: o encoder reinicia com a nova fonte e os
    // espectadores continuam conectados (retomam no próximo keyframe).
    let (switch_tx, mut switch_rx) = tokio::sync::mpsc::unbounded_channel::<Source>();
    *SWITCH.lock().unwrap() = Some(switch_tx);
    let switcher = async {
        while let Some(src) = switch_rx.recv().await {
            match capture_for(&src, gfx) {
                Ok(c) => {
                    log(crate::tr!("Fonte alterada para {}.", "Source changed to {}.", source_desc(&src)));
                    set_live_source(&src);
                    *current_source.lock().unwrap() = src;
                    let _ = cap_tx.send(c);
                    USER_SWITCH.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => log(crate::tr!("Não foi possível trocar a fonte: {e:#}", "Could not change the source: {e:#}")),
            }
        }
    };
    let low_encoder = low_encoder_loop(&o, cap_rx.clone(), enc, cpu_copy, gfx, low_br_rx, vtx_low.clone(), bytes_out.clone(), viewers.clone());
    let encoder = encoder_loop(&o, cap_rx, enc, cpu_copy, br_rx, vtx.clone(), bytes_out.clone(), gfx, viewers.clone());
    let vtx_preview = vtx.clone();
    let rec_rx = vtx.subscribe();

    // Qualidade: bitrate automático (se ligado) e versão leve para quem tem a conexão mais fraca.
    let controller = bitrate_controller(start_br, start_br, o.auto_bitrate, br_tx, low_br_tx, viewers.clone());

    let accept = {
        let ep = ep.clone();
        let viewers = viewers.clone();
        let password = o.password.clone();
        let approval = o.approval;
        async move {
            while let Some(inc) = ep.accept().await {
                let (vtx, atx, viewers, password) = (vtx.clone(), atx.clone(), viewers.clone(), password.clone());
                let (chat_tx, vtx_low) = (chat_tx.clone(), vtx_low.clone());
                tokio::spawn(async move {
                    if let Err(e) = handle_viewer(inc, vtx, vtx_low, atx, chat_tx, audio_fmt, approval, password, viewers).await {
                        log(crate::tr!("[espectador] {e:#}", "[viewer] {e:#}"));
                    }
                });
            }
        }
    };

    let stats = async {
        let mut last = 0u64;
        let mut tick: u64 = 0;
        // Por espectador: (bytes enviados, pacotes perdidos, pacotes enviados) na medição anterior.
        let mut prev: HashMap<SocketAddr, (u64, u64, u64)> = HashMap::new();
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let now = bytes_out.load(Ordering::Relaxed);
            let mbps = (now - last) as f64 * 8.0 / 2.0 / 1e6;
            last = now;
            let list: Vec<state::ViewerRow> = {
                let v = viewers.lock().unwrap();
                prev.retain(|a, _| v.contains_key(a));
                let mut rows: Vec<state::ViewerRow> = v
                    .iter()
                    .map(|(a, vw)| {
                        let s = vw.conn.stats();
                        let cur = (s.udp_tx.bytes, s.path.lost_packets, s.path.sent_packets);
                        let p = prev.insert(*a, cur).unwrap_or(cur);
                        let sent = cur.2 - p.2;
                        state::ViewerRow {
                            key: a.to_string(),
                            id: vw.id.clone(),
                            name: vw.name.clone(),
                            ip: a.ip().to_canonical().to_string(),
                            ping_ms: s.path.rtt.as_millis() as u32,
                            loss: if sent > 0 { (cur.1 - p.1) as f64 * 100.0 / sent as f64 } else { 0.0 },
                            mbps: (cur.0 - p.0) as f64 * 8.0 / 2.0 / 1e6,
                            version: vw.version.clone(),
                            low: vw.low.load(Ordering::Relaxed),
                        }
                    })
                    .collect();
                rows.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
                rows
            };
            // Resumo por minuto no arquivo de log (para investigar problemas depois).
            tick += 1;
            if tick % 30 == 0 {
                let pause = PAUSES.lock().unwrap().worst(Instant::now(), Duration::from_secs(60));
                let (target, low, priv_) = state::host(|h| (h.bitrate, h.low_active.then_some(h.low_bitrate), h.privacy));
                let who: Vec<String> = list
                    .iter()
                    .map(|v| format!("{} ping {} ms, perda {:.1}%, {:.1} Mbps{}", v.name, v.ping_ms, v.loss, v.mbps, if v.low { ", versão leve" } else { "" }))
                    .collect();
                crate::logfile::write(&format!(
                    "[resumo] saída {mbps:.1} Mbps, alvo {target} Mbps, maior pausa do encoder {pause} ms{}{} | {} espectador(es){}{}",
                    low.map(|b| format!(", versão leve {b} Mbps")).unwrap_or_default(),
                    if priv_ { ", privacidade ligada" } else { "" },
                    list.len(),
                    if who.is_empty() { "" } else { ": " },
                    who.join("; ")
                ));
            }
            state::host(|h| {
                h.mbps = mbps;
                let target = h.bitrate as f32;
                state::push_sample(&mut h.history, state::Sample { mbps: mbps as f32, fps: target, ..Default::default() });
                h.viewers = list;
            });
        }
    };

    let renew = async {
        loop {
            tokio::time::sleep(Duration::from_secs(25 * 60)).await;
            if let Some(m) = &mapping {
                let _ = m.renew().await;
            }
        }
    };

    let preview = preview_loop(vtx_preview);
    // Gravação e replay instantâneo (o que os espectadores recebem, sem codificar de novo).
    let recorder = crate::record::run(o.ffmpeg.clone(), rec_rx, audio_fmt.map(|_| pcm_tx.subscribe()), audio_fmt, o.fps);

    // Códigos de resposta (hole punching): abre o firewall deste lado para cada espectador liberado.
    let puncher = async {
        while let Some(addrs) = punch_rx.recv().await {
            let list: Vec<String> = addrs.iter().map(|a| a.ip().to_canonical().to_string()).collect();
            log(crate::tr!("[conexão] liberando espectador ({}) por 20 segundos...", "[connection] allowing viewer ({}) for 20 seconds...", list.join(", ")));
            // Quem tenta entrar sem caminho até você (ex.: sem IPv6 quando você só aceita IPv6).
            let viewer_v6 = addrs.iter().any(|a| invite::kind_of(a.ip()) == Some(invite::AddrKind::PublicV6));
            let viewer_vpn = addrs.iter().any(|a| invite::kind_of(a.ip()) == Some(invite::AddrKind::Vpn));
            let blocked = match state::host(|h| h.reach_level) {
                1 => !viewer_v6,
                2 => !viewer_vpn,
                3 => true,
                _ => false,
            };
            if blocked {
                let n = state::host(|h| {
                    h.blocked_tries += 1;
                    h.blocked_tries
                });
                log(crate::tr!(
                    "⚠ Alguém tentou entrar e não conseguiu ({n}ª vez): a internet dele não tem IPv6 e você só aceita IPv6. Ligue o UPnP no modem (veja \"Quem consegue te assistir\").",
                    "⚠ Someone tried to join and couldn't ({n} so far): their internet has no IPv6 and you only accept IPv6. Turn on UPnP in your router (see \"Who can watch you\")."
                ));
                crate::sounds::play(crate::sounds::Sound::Request);
            }
            let sock = punch_sock.clone();
            tokio::spawn(async move { net::punch(&sock, &addrs).await });
        }
    };

    let addr_watch = watch_addrs(o.port, &punch_sock, router_addr, direct, addrs, id.fingerprint, _room.as_ref());

    let res = tokio::select! {
        r = encoder => r,
        r = low_encoder => r,
        _ = puncher => Ok(()),
        _ = switcher => Ok(()),
        _ = preview => Ok(()),
        _ = recorder => Ok(()),
        _ = tracker => Ok(()),
        _ = follower => Ok(()),
        _ = accept => Ok(()),
        _ = stats => Ok(()),
        _ = chat_log => Ok(()),
        _ = audio_follower => Ok(()),
        _ = addr_watch => Ok(()),
        _ = controller => Ok(()),
        _ = renew => Ok(()),
        _ = stop => Ok(()),
        _ = STOP_REQUEST.notified() => Ok(()),
    };
    *PUNCH.lock().unwrap() = None;
    *SWITCH.lock().unwrap() = None;
    PRIVACY.store(false, Ordering::Relaxed);
    crate::audio::MUTE.store(false, Ordering::Relaxed);
    *crate::audio::PCM_TAP.lock().unwrap() = None;
    DECISIONS.lock().unwrap().clear();
    CONNS.lock().unwrap().clear();
    BANNED.lock().unwrap().clear();
    *CHAT.lock().unwrap() = None;
    *ROSTER.lock().unwrap() = None;
    MEMBERS.lock().unwrap().clear();
    TOKENS.lock().unwrap().clear();
    SLOTS.lock().unwrap().clear();
    crate::viewer::cleanup_osd_avatars();
    ep.close(5u32.into(), b"transmissao encerrada pelo host");
    if let Some(m) = &mapping {
        m.remove().await;
    }
    res
}

/// Token aleatório para reconexão (identifica um espectador já aprovado nesta transmissão).
fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
async fn handle_viewer(
    inc: quinn::Incoming,
    vtx: broadcast::Sender<VideoChunk>,
    vtx_low: broadcast::Sender<VideoChunk>,
    atx: broadcast::Sender<Bytes>,
    chat_tx: broadcast::Sender<ChatMsg>,
    audio_fmt: Option<(u32, u16)>,
    approval: bool,
    password: Option<String>,
    viewers: Viewers,
) -> Result<()> {
    // Tentativas paralelas do espectador que perderam a corrida terminam aqui, sem log.
    let Ok(conn) = inc.await else { return Ok(()) };
    let addr = conn.remote_address();
    let shown = addr.ip().to_canonical();
    if BANNED.lock().unwrap().contains(&shown) {
        conn.close(2u32.into(), b"removido pelo transmissor");
        return Ok(());
    }

    // Primeiro stream do viewer = senha (pode ser vazia). Trafega criptografada (TLS 1.3).
    let Ok(Ok(mut auth)) = tokio::time::timeout(Duration::from_secs(5), conn.accept_uni()).await else { return Ok(()) };
    let pw = auth.read_to_end(1024).await?;
    if let Some(p) = &password {
        if pw != p.as_bytes() {
            log(crate::tr!("[espectador] {shown} recusado: senha incorreta", "[viewer] {shown} rejected: incorrect password"));
            tokio::time::sleep(Duration::from_secs(1)).await; // freia tentativas de adivinhar a senha
            conn.close(1u32.into(), b"senha incorreta");
            return Ok(());
        }
    }

    // Canal de controle (nome, chat, reações). Espectadores de versões antigas não o abrem.
    let mut ctl: Option<(quinn::SendStream, tokio::io::Lines<BufReader<quinn::RecvStream>>)> = None;
    let mut name = shown.to_string();
    let mut token_in: Option<String> = None;
    let mut avatar: Option<Arc<Vec<u8>>> = None;
    let mut version = String::new();
    let mut proto = 0u64;
    let mut trust_hash: Option<String> = None;
    let mut own_room: Option<String> = None;
    if let Ok(Ok((send, recv))) = tokio::time::timeout(Duration::from_secs(3), conn.accept_bi()).await {
        let mut lines = BufReader::new(recv).lines();
        if let Ok(Ok(Some(l))) = tokio::time::timeout(Duration::from_secs(3), lines.next_line()).await {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) {
                let n = control::clean_name(v["name"].as_str().unwrap_or(""));
                if !n.is_empty() {
                    name = n;
                }
                own_room = v["room"].as_str().and_then(crate::room::parse_code);
                token_in = v["token"].as_str().map(|t| t.chars().take(64).collect());
                avatar = v["avatar"].as_str().and_then(crate::avatar::from_b64);
                version = v["v"].as_str().unwrap_or("").chars().take(16).collect();
                proto = v["p"].as_u64().unwrap_or(1);
                trust_hash = v["vk"].as_str().filter(|k| (32..=128).contains(&k.len())).map(control::key_hash);
            }
        }
        ctl = Some((send, lines));
    }
    // Versão incompatível: recusa com uma mensagem clara (o espectador mostra "atualize o GameStream").
    if ctl.is_some() && proto < control::MIN_PROTOCOL as u64 {
        log(crate::tr!("[espectador] {shown} recusado: versão {version} antiga demais", "[viewer] {shown} rejected: version {version} is too old"));
        conn.close(4u32.into(), b"versao antiga: atualize o GameStream");
        return Ok(());
    }
    let mut who = if name == shown.to_string() { name.clone() } else { format!("{name} ({shown})") };
    if avatar.is_some() {
        who.push_str(crate::i18n::t(" [com foto]"));
    }

    // Quem já foi aprovado nesta transmissão e caiu volta direto (sem sala de espera).
    let returning = token_in.as_ref().is_some_and(|t| TOKENS.lock().unwrap().contains(t));
    let token = match &token_in {
        Some(t) if returning => t.clone(),
        _ => new_token(),
    };

    // Já aprovado numa transmissão anterior: entra direto.
    let trusted = trust_hash.as_deref().is_some_and(crate::settings::is_trusted);
    if approval && !returning && trusted {
        log(crate::tr!("[espectador] {who} entrou direto (já aprovado antes)", "[viewer] {who} joined directly (approved before)"));
    }

    // Sala de espera: aguarda o transmissor aprovar (até 2 minutos).
    if approval && !returning && !trusted {
        let id = NEXT_PENDING.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        DECISIONS.lock().unwrap().insert(id, tx);
        state::host(|h| h.pending.push((id, who.clone())));
        crate::sounds::play(crate::sounds::Sound::Join);
        log(crate::tr!("[espectador] {who} aguardando aprovação", "[viewer] {who} waiting for approval"));
        let approved = tokio::select! {
            r = tokio::time::timeout(Duration::from_secs(120), rx) => matches!(r, Ok(Ok(true))),
            _ = conn.closed() => false,
        };
        DECISIONS.lock().unwrap().remove(&id);
        state::host(|h| h.pending.retain(|(p, _)| *p != id));
        if !approved {
            log(crate::tr!("[espectador] {who} não aprovado", "[viewer] {who} not approved"));
            conn.close(3u32.into(), b"entrada recusada pelo transmissor");
            return Ok(());
        }
    }
    // Aprovado (agora ou antes): lembra para as próximas transmissões (atualiza o nome).
    if approval {
        if let Some(h) = &trust_hash {
            crate::settings::trust(h, &name);
        }
    }
    // Quem entra na sua transmissão também vira amigo (menos você mesmo, assistindo daqui).
    if let Some(code) = own_room.filter(|c| crate::room::own_code().as_ref() != Some(c)) {
        let n = if name == shown.to_string() { "" } else { name.as_str() };
        if crate::settings::add_visitor(&code, n, avatar.as_deref().map(|a| a.as_slice())) {
            log(crate::tr!("[amigos] {name} entrou na sua lista de amigos.", "[friends] {name} was added to your friends list."));
        }
    }
    TOKENS.lock().unwrap().insert(token.clone());
    let member_id = format!("v{}", NEXT_MEMBER.fetch_add(1, Ordering::Relaxed));
    MEMBERS.lock().unwrap().push(MemberEntry {
        m: state::Member { id: member_id.clone(), name: name.clone(), host: false },
        avatar: avatar.clone(),
    });
    if let Some(a) = &avatar {
        state::host(|h| {
            h.avatars.insert(member_id.clone(), a.clone());
        });
        if let Some(tx) = ROSTER.lock().unwrap().as_ref() {
            let _ = tx.send(avatar_msg(&member_id, a));
        }
    }
    publish_roster();

    let lagged = Arc::new(AtomicU64::new(0));
    let stalled_ms = Arc::new(AtomicU64::new(0));
    let low = Arc::new(AtomicBool::new(false));
    let low_req = Arc::new(AtomicBool::new(false));
    conn.set_send_window(net::send_window_for(state::host(|h| h.bitrate)));
    viewers.lock().unwrap().insert(
        addr,
        Viewer {
            conn: conn.clone(),
            lagged: lagged.clone(),
            stalled_ms: stalled_ms.clone(),
            name: name.clone(),
            id: member_id.clone(),
            version: version.clone(),
            low: low.clone(),
            low_req: low_req.clone(),
        },
    );
    CONNS.lock().unwrap().insert(addr.to_string(), conn.clone());
    SLOTS.lock().unwrap().insert(addr.to_string(), Slot { trust: trust_hash.clone(), name: name.clone(), token: token.clone() });
    if returning {
        log(crate::tr!("[espectador] + {who} reconectado", "[viewer] + {who} reconnected"));
    } else {
        log(crate::tr!("[espectador] + {who} conectado", "[viewer] + {who} connected"));
        if !approval || trusted {
            crate::sounds::play(crate::sounds::Sound::Join); // com sala de espera, o aviso tocou na chegada
        }
    }
    if ctl.is_none() {
        log(crate::tr!(
            "[espectador] {who} usa uma versão antiga do GameStream (sem chat e lista da sala). Peça para ele abrir o app de novo para atualizar.",
            "[viewer] {who} uses an old GameStream version (no chat or room list). Ask them to reopen the app to update.",
        ));
    }

    let video = {
        let (conn, low) = (conn.clone(), low.clone());
        let mut rx = vtx.subscribe();
        async move {
            let mut s = conn.open_uni().await?;
            s.write_all(&[net::STREAM_VIDEO]).await?;
            let mut waiting_keyframe = true;
            let mut on_low = false;
            loop {
                // Troca entre a versão normal e a leve (no próximo quadro-chave da outra).
                let want = low.load(Ordering::Relaxed);
                if want != on_low && (!want || LOW_LIVE.load(Ordering::Relaxed)) {
                    rx = if want { vtx_low.subscribe() } else { vtx.subscribe() };
                    on_low = want;
                    waiting_keyframe = true;
                }
                let Ok(r) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await else { continue };
                match r {
                    Ok(c) => {
                        // Este espectador está mais de 1 s atrás do encoder: descarta o que está na fila e
                        // recomeça no próximo keyframe (mantém a latência baixa; o bitrate automático reage).
                        if !waiting_keyframe && c.at.elapsed() > Duration::from_secs(1) {
                            while rx.try_recv().is_ok() {}
                            lagged.fetch_add(1, Ordering::Relaxed);
                            waiting_keyframe = true;
                            continue;
                        }
                        let t0 = Instant::now();
                        if waiting_keyframe {
                            let Some(off) = c.vps else { continue };
                            waiting_keyframe = false;
                            s.write_all(&net::frame(&c.raw[off..])).await?;
                        } else {
                            s.write_all(&c.framed).await?;
                        }
                        // Escrita demorada = buffer de envio cheio = a rede não está dando conta.
                        let ms = t0.elapsed().as_millis() as u64;
                        if ms > 20 {
                            stalled_ms.fetch_add(ms, Ordering::Relaxed);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        lagged.fetch_add(1, Ordering::Relaxed);
                        waiting_keyframe = true;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            anyhow::Ok(())
        }
    };

    let audio = {
        let conn = conn.clone();
        let mut rx = atx.subscribe();
        async move {
            let Some((rate, ch)) = audio_fmt else {
                std::future::pending::<()>().await;
                unreachable!()
            };
            let mut s = conn.open_uni().await?;
            let mut hdr = vec![net::STREAM_AUDIO_OPUS];
            hdr.extend_from_slice(&rate.to_le_bytes());
            hdr.extend_from_slice(&ch.to_le_bytes());
            s.write_all(&hdr).await?;
            loop {
                match rx.recv().await {
                    Ok(b) => s.write_all(&b).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            anyhow::Ok(())
        }
    };

    // Estatísticas para o viewer: perda de pacotes medida aqui (ele não tem como saber sozinho).
    let stats = {
        let (conn, low) = (conn.clone(), low.clone());
        async move {
            let mut s = conn.open_uni().await?;
            s.write_all(&[net::STREAM_STATS]).await?;
            let mut prev = conn.stats().path;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let now = conn.stats().path;
                let (sent, lost) = (now.sent_packets - prev.sent_packets, now.lost_packets - prev.lost_packets);
                let loss = if sent > 0 { lost as f64 * 100.0 / sent as f64 } else { 0.0 };
                let target = if low.load(Ordering::Relaxed) { state::host(|h| h.low_bitrate) } else { state::host(|h| h.bitrate) };
                let pause = PAUSES.lock().unwrap().worst(Instant::now(), Duration::from_millis(1100));
                // Quanto a imagem sai daqui depois do som (a versão leve espera um quadro de 30 FPS, não de 60).
                let lag = crate::sync::host_lag().map(|l| l + if low.load(Ordering::Relaxed) { 17 } else { 0 });
                let lag = lag.map(|l| format!(";lag={l}")).unwrap_or_default();
                s.write_all(format!("loss={loss:.2};target={target};pause={pause}{lag}\n").as_bytes()).await?;
                prev = now;
            }
            #[allow(unreachable_code)]
            anyhow::Ok(())
        }
    };

    // Mensagens do espectador (chat, reações, apontar, desenhar) e para ele (chat de todos, lista da sala).
    let control_task = {
        let (chat_tx, name) = (chat_tx.clone(), name.clone());
        let (low, low_req) = (low.clone(), low_req.clone());
        let member_id = member_id.clone();
        async move {
            let Some((mut send, mut lines)) = ctl else {
                std::future::pending::<()>().await;
                unreachable!()
            };
            let mut roster_rx = ROSTER.lock().unwrap().as_ref().map(|tx| tx.subscribe());
            control::send(
                &mut send,
                &serde_json::json!({
                    "t": "welcome", "host": crate::settings::nick(), "token": token, "you": member_id,
                    "v": env!("CARGO_PKG_VERSION"), "p": control::PROTOCOL,
                }),
            )
            .await?;
            let avatars: Vec<serde_json::Value> =
                MEMBERS.lock().unwrap().iter().filter_map(|e| e.avatar.as_ref().map(|a| avatar_msg(&e.m.id, a))).collect();
            for a in avatars {
                control::send(&mut send, &a).await?;
            }
            control::send(&mut send, &roster_json()).await?;
            if privacy() {
                control::send(&mut send, &serde_json::json!({ "t": "privacy", "on": true })).await?;
            }
            control::send(&mut send, &image().to_json()).await?;
            let mut chat_rx = chat_tx.subscribe();
            let mut open = true;
            // Avisa o espectador quando ele passa a receber a versão leve (e quando volta).
            let mut low_sent = false;
            let mut low_tick = tokio::time::interval(Duration::from_secs(1));
            // Limite de mensagens: 8 a cada 10 s.
            let mut recent: std::collections::VecDeque<Instant> = Default::default();
            // Apontar: no máximo 4 a cada 3 s.
            let mut pings: std::collections::VecDeque<Instant> = Default::default();
            loop {
                tokio::select! {
                    l = lines.next_line(), if open => {
                        let Some(l) = l? else { open = false; continue };
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) else { continue };
                        match v["t"].as_str().unwrap_or("") {
                            t @ ("chat" | "react") => {
                                while recent.front().is_some_and(|t| t.elapsed() > Duration::from_secs(10)) {
                                    recent.pop_front();
                                }
                                if recent.len() >= 8 {
                                    continue;
                                }
                                let msg = if t == "chat" {
                                    control::clean_text(v["text"].as_str().unwrap_or("")).map(|text| ChatMsg { id: member_id.clone(), from: name.clone(), text, react: false, ping: None, draw: None })
                                } else {
                                    control::clean_react(v["r"].as_str().unwrap_or("")).map(|text| ChatMsg { id: member_id.clone(), from: name.clone(), text, react: true, ping: None, draw: None })
                                };
                                if let Some(m) = msg {
                                    recent.push_back(Instant::now());
                                    let _ = chat_tx.send(m);
                                }
                            }
                            "ping" => {
                                while pings.front().is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
                                    pings.pop_front();
                                }
                                if let (true, Some(p)) = (pings.len() < 4, control::clean_point(&v)) {
                                    pings.push_back(Instant::now());
                                    let _ = chat_tx.send(ChatMsg { id: member_id.clone(), from: name.clone(), text: String::new(), react: false, ping: Some(p), draw: None });
                                }
                            }
                            "draw" => {
                                // Desenhar: no máximo 3 traços a cada 3 s (divide o limite com apontar).
                                while pings.front().is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
                                    pings.pop_front();
                                }
                                if let (true, Some(pts)) = (pings.len() < 3, control::clean_stroke(&v)) {
                                    pings.push_back(Instant::now());
                                    let _ = chat_tx.send(ChatMsg { id: member_id.clone(), from: name.clone(), text: String::new(), react: false, ping: None, draw: Some(pts) });
                                }
                            }
                            "quality_req" => {
                                // "Economizar dados": o espectador pede a versão leve (ou volta à normal).
                                let want = v["low"] == true;
                                if low_req.swap(want, Ordering::Relaxed) != want {
                                    low.store(want, Ordering::Relaxed);
                                    log(if want {
                                        crate::tr!("[qualidade] {name} pediu a versão leve (economizar dados).", "[quality] {name} asked for the light version (save data).")
                                    } else {
                                        crate::tr!("[qualidade] {name} voltou para a qualidade normal.", "[quality] {name} went back to normal quality.")
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                    m = chat_rx.recv() => match m {
                        Ok(m) => control::send(&mut send, &m.to_json()).await?,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                    },
                    r = async { match roster_rx.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => match r {
                        Ok(v) => control::send(&mut send, &v).await?,
                        Err(broadcast::error::RecvError::Lagged(_)) => control::send(&mut send, &roster_json()).await?,
                        Err(broadcast::error::RecvError::Closed) => roster_rx = None,
                    },
                    _ = low_tick.tick() => {
                        let l = low.load(Ordering::Relaxed);
                        if l != low_sent {
                            low_sent = l;
                            control::send(&mut send, &serde_json::json!({ "t": "quality", "low": l })).await?;
                        }
                    }
                }
            }
            #[allow(unreachable_code)]
            anyhow::Ok(())
        }
    };

    // Versões antigas ainda podem ligar a câmera (até a v0.9.23): recusa o vídeo dela, sem afetar o resto.
    let refuse_cams = {
        let conn = conn.clone();
        async move {
            loop {
                let mut st = conn.accept_uni().await?;
                let _ = st.stop(0u32.into());
            }
            #[allow(unreachable_code)]
            anyhow::Ok(())
        }
    };

    let res: Result<()> = tokio::select! {
        r = video => r,
        r = audio => r,
        r = stats => r,
        r = control_task => r,
        r = refuse_cams => r,
        e = conn.closed() => Err(e.into()),
    };
    viewers.lock().unwrap().remove(&addr);
    CONNS.lock().unwrap().remove(&addr.to_string());
    SLOTS.lock().unwrap().remove(&addr.to_string());
    MEMBERS.lock().unwrap().retain(|e| e.m.id != member_id);
    state::host(|h| {
        h.avatars.remove(&member_id);
    });
    publish_roster();
    match res {
        Err(e) => log(crate::tr!("[espectador] - {who} desconectado ({e})", "[viewer] - {who} disconnected ({e})")),
        Ok(()) => log(crate::tr!("[espectador] - {who} desconectado", "[viewer] - {who} disconnected")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn encoder_pauses() {
        use super::*;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut p = Pauses::default();
        for i in 0..=60 {
            p.frame(at(i * 16)); // 60 FPS: nenhuma pausa
        }
        assert_eq!(p.worst(at(965), Duration::from_secs(1)), 0);
        p.frame(at(1260)); // engasgou 300 ms
        p.frame(at(1276));
        assert_eq!(p.worst(at(1280), Duration::from_secs(1)), 300);
        // A que ainda não acabou também conta; a antiga sai da janela.
        assert_eq!(p.worst(at(2676), Duration::from_secs(1)), 1400);
        p.frame(at(2676));
        assert_eq!(p.worst(at(2680), Duration::from_secs(1)), 1400);
        assert_eq!(p.worst(at(2680), Duration::from_secs(60)), 1400);
    }

    #[test]
    fn old_nvidia_driver() {
        let e = "[hevc_nvenc @ 0] Driver does not support the required nvenc API version. Required: 13.1 Found: 13.0\n\
                 [hevc_nvenc @ 0] The minimum required Nvidia driver for nvenc is 610.00 or newer";
        assert!(super::is_old_driver_error(e));
        // PC sem placa NVIDIA: nada a baixar.
        assert!(!super::is_old_driver_error("[hevc_nvenc @ 0] Cannot load nvEncodeAPI64.dll"));
        assert!(!super::is_old_driver_error("[hevc_nvenc @ 0] No capable devices found"));
    }
}

//! Viewer: conecta no host via QUIC (tenta todos os endereços do convite ao mesmo tempo),
//! decodifica o HEVC na GPU (mpv, modo baixa latência) e toca o áudio com buffer curto.
//! O painel de controles (volume, zoom no scroll, tela cheia) roda dentro da janela do mpv
//! (assets/overlay.lua); volume/mudo são sincronizados com o app via IPC (named pipe).

use std::{
    future::Future,
    net::SocketAddr,
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    net::windows::named_pipe::ClientOptions,
    process::Command,
    task::JoinSet,
};

use crate::{
    audio, invite, net,
    state::{self, log, view_phase, ViewCtl, ViewPhase},
    sync,
};

pub struct ViewOpts {
    pub invite: String,
    pub password: Option<String>,
    pub mpv: Option<String>,
    /// Saída de áudio (None = padrão do Windows).
    pub audio_device: Option<String>,
}

/// Procura o mpv.exe ao lado do gamestream.exe; senão, usa o do PATH.
pub fn find_mpv(explicit: Option<String>) -> PathBuf {
    if let Some(p) = explicit {
        return p.into();
    }
    if let Ok(exe) = std::env::current_exe() {
        let local = exe.with_file_name("mpv.exe");
        if local.exists() {
            return local;
        }
    }
    "mpv".into()
}

const OVERLAY_LUA: &str = include_str!("../assets/overlay.lua");

/// Grava o script do painel (embutido no .exe) numa pasta temporária e devolve o caminho.
fn overlay_script() -> Option<PathBuf> {
    let p = std::env::temp_dir().join(format!("gamestream-overlay-{}.lua", env!("CARGO_PKG_VERSION")));
    if std::fs::read_to_string(&p).ok().as_deref() != Some(OVERLAY_LUA) {
        std::fs::write(&p, OVERLAY_LUA).ok()?;
    }
    Some(p)
}

/// Fontes dos controles (as mesmas do app: Inter e os ícones Phosphor), numa pasta só delas.
fn overlay_fonts() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!("gamestream-fonts-{}", env!("CARGO_PKG_VERSION")));
    std::fs::create_dir_all(&dir).ok()?;
    let fonts: [(&str, &[u8]); 3] = [
        ("Inter-Regular.ttf", include_bytes!("../assets/fonts/Inter-Regular.ttf")),
        ("Inter-SemiBold.ttf", include_bytes!("../assets/fonts/Inter-SemiBold.ttf")),
        ("Phosphor.ttf", egui_phosphor::Variant::Regular.font_bytes()),
    ];
    for (name, data) in fonts {
        let p = dir.join(name);
        if std::fs::metadata(&p).map(|m| m.len()).ok() != Some(data.len() as u64) {
            std::fs::write(&p, data).ok()?;
        }
    }
    Some(dir)
}

/// Comando que passa o tema do app para os controles do vídeo, se ele mudou desde `last`.
pub fn theme_cmd(last: &mut String) -> Option<String> {
    let t = crate::gui::overlay_theme();
    if t == *last {
        return None;
    }
    let cmd = format!(r#"{{"command":["set_property","user-data/gs/theme","{t}"]}}"#);
    *last = t;
    Some(cmd)
}

/// Argumentos do mpv em modo baixa latência lendo HEVC do stdin.
/// `mode` = "viewer" (com controles de som) ou "preview" (prévia do host, sem som).
pub fn mpv_args(mode: &str, title: &str, ipc: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = [
        "--profile=low-latency",
        "--untimed",
        "--cache=no",
        "--hwdec=auto",
        "--vd-lavc-threads=1",
        "--video-latency-hacks=yes",
        "--swapchain-depth=2",
        "--demuxer-lavf-format=hevc",
        "--demuxer-lavf-probesize=32",
        "--demuxer-lavf-analyzeduration=0",
        "--audio=no",
        "--osc=no",
        "--keep-open=no",
        "--force-window=immediate",
        "--really-quiet",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.push(format!("--title={title}"));
    if mode == "preview" {
        a.push("--autofit=40%".into());
    }
    if let Some(p) = overlay_script() {
        a.push(format!("--script={}", p.display()));
        let lang = if crate::settings::is_en() { "en" } else { "pt" };
        a.push(format!("--script-opts=gs-mode={mode},gs-lang={lang},gs-theme={}", crate::gui::overlay_theme()));
        if let Some(d) = overlay_fonts() {
            a.push(format!("--osd-fonts-dir={}", d.display()));
        }
    }
    if let Some(pipe) = ipc {
        a.push(format!("--input-ipc-server={pipe}"));
    }
    // Opções extras do mpv (para testes automatizados, ex.: "--vo=null" para rodar sem janela).
    if let Ok(extra) = std::env::var("GAMESTREAM_MPV_ARGS") {
        a.extend(extra.split_whitespace().map(String::from));
    }
    a.push("-".into());
    a
}

/// Ações do usuário na janela do vídeo (chat e reações digitados no próprio vídeo).
#[derive(Debug, Clone)]
pub enum OverlayEv {
    Chat(String),
    React(String),
    /// Apontar na tela (posição no vídeo, 0..1).
    Ping(f32, f32),
    /// Desenho rápido (traço com pontos no vídeo, 0..1).
    Draw(Vec<(f32, f32)>),
    /// Salvar os últimos 30 s (botão "Clipe" do painel).
    Clip,
    /// A pessoa fechou a janela (X, Alt+F4 ou Q).
    Close,
}

/// O que a interface (ou o terminal) manda para o transmissor.
#[derive(Debug, Clone)]
enum Outgoing {
    Chat(String),
    React(String),
    Draw(Vec<(f32, f32)>),
    /// Aplicar o ajuste de imagem no player (local, não vai para o transmissor).
    ApplyImage,
    /// Aviso curto na janela do vídeo (local).
    Toast(String),
}

/// Ajuste de imagem que você escolheu (None = usar o do transmissor). Vale para as próximas sessões.
static IMAGE_OVERRIDE: std::sync::LazyLock<Mutex<Option<crate::control::Image>>> = std::sync::LazyLock::new(|| Mutex::new(None));

/// Escolhe o seu ajuste de imagem (None = o mesmo do transmissor).
pub fn set_image_override(img: Option<crate::control::Image>) {
    *IMAGE_OVERRIDE.lock().unwrap() = img;
    out(Outgoing::ApplyImage);
}

/// O ajuste que vale agora: o seu, ou o do transmissor.
fn effective_image() -> crate::control::Image {
    IMAGE_OVERRIDE.lock().unwrap().unwrap_or_else(|| state::view(|v| v.host_image))
}

static OUT: std::sync::LazyLock<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Outgoing>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

fn out(m: Outgoing) {
    if let Some(tx) = OUT.lock().unwrap().as_ref() {
        let _ = tx.send(m);
    }
}

/// Envia uma mensagem no chat da transmissão que você está assistindo.
pub fn send_chat(text: &str) {
    if let Some(t) = crate::control::clean_text(text) {
        out(Outgoing::Chat(t));
    }
}

/// Desenho (pelo terminal; na janela do vídeo é segurar o botão direito e arrastar).
pub fn send_draw(pts: Vec<(f32, f32)>) {
    out(Outgoing::Draw(pts));
}

pub fn send_react(r: &str) {
    if let Some(r) = crate::control::clean_react(r) {
        out(Outgoing::React(r));
    }
}

/// Mostra um aviso curto na janela do vídeo (se houver uma aberta).
pub fn toast(text: &str) {
    out(Outgoing::Toast(text.to_string()));
}

/// Comando IPC que mostra uma mensagem/reação na janela do vídeo.
/// "Volto já" na janela do vídeo (modo privacidade do transmissor).
pub fn osd_privacy_cmd(on: bool, host: &str) -> String {
    serde_json::json!({ "command": ["script-message", "gs-privacy", if on { "1" } else { "0" }, host] }).to_string()
}

pub fn osd_chat_cmd(m: &crate::control::ChatMsg) -> String {
    if let Some(pts) = &m.draw {
        let s: Vec<String> = pts.iter().map(|(x, y)| format!("{x:.4},{y:.4}")).collect();
        return serde_json::json!({ "command": ["script-message", "gs-draw", m.from, s.join(";")] }).to_string();
    }
    if let Some((x, y)) = m.ping {
        return serde_json::json!({ "command": ["script-message", "gs-ping", m.from, x.to_string(), y.to_string()] }).to_string();
    }
    let kind = if m.react { "gs-react" } else { "gs-chat" };
    serde_json::json!({ "command": ["script-message", kind, m.from, m.text] }).to_string()
}

/// Lado do avatar na janela do vídeo (pixels).
const OSD_AVATAR: u32 = 40;

/// Grava o avatar redondo em BGRA pré-multiplicado (formato do `overlay-add` do mpv) numa pasta
/// temporária e devolve o caminho. O nome do arquivo depende do conteúdo, então só é gravado uma vez.
fn avatar_bgra_file(png: &[u8]) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    png.hash(&mut h);
    let path = std::env::temp_dir().join(format!("gamestream-av-{}-{:016x}.bgra", std::process::id(), h.finish()));
    if path.exists() {
        return Some(path);
    }
    if !crate::avatar::valid(png) {
        return None;
    }
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .resize_exact(OSD_AVATAR, OSD_AVATAR, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let c = (OSD_AVATAR as f32 - 1.0) / 2.0;
    let r = OSD_AVATAR as f32 / 2.0;
    let mut out = Vec::with_capacity((OSD_AVATAR * OSD_AVATAR * 4) as usize);
    for (x, y, p) in img.enumerate_pixels() {
        let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
        let a = p[3] as f32 / 255.0 * (r - d).clamp(0.0, 1.0);
        out.extend_from_slice(&[(p[2] as f32 * a) as u8, (p[1] as f32 * a) as u8, (p[0] as f32 * a) as u8, (a * 255.0) as u8]);
    }
    std::fs::write(&path, out).ok()?;
    Some(path)
}

/// Apaga os avatares temporários deste processo.
pub fn cleanup_osd_avatars() {
    let prefix = format!("gamestream-av-{}-", std::process::id());
    if let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Comando IPC com quem está na sala (nome, avatar, transmissor, jogando) para a coluna de avatares
/// da janela do vídeo (como no Discord: passe o mouse para ver o nome).
pub fn members_osd_cmd(list: &[state::Member], avatars: &std::collections::HashMap<String, Arc<Vec<u8>>>) -> String {
    let arr: Vec<serde_json::Value> = list
        .iter()
        .take(16)
        .map(|m| {
            let file = avatars.get(&m.id).and_then(|a| avatar_bgra_file(a)).map(|p| p.display().to_string());
            serde_json::json!({ "id": m.id, "name": m.name, "host": m.host, "file": file, "size": OSD_AVATAR })
        })
        .collect();
    serde_json::json!({ "command": ["script-message", "gs-members", serde_json::Value::Array(arr).to_string()] }).to_string()
}

fn osd_status_cmd(text: &str) -> String {
    serde_json::json!({ "command": ["script-message", "gs-status", text] }).to_string()
}

/// Evento "client-message" do mpv vindo do painel (chat/reação digitados no vídeo).
fn overlay_event(v: &serde_json::Value) -> Option<OverlayEv> {
    if v["event"] != "client-message" {
        return None;
    }
    let args = v["args"].as_array()?;
    let text = args.get(1)?.as_str()?.to_string();
    match args.first()?.as_str()? {
        "gs-out-chat" => Some(OverlayEv::Chat(text)),
        "gs-out-react" => Some(OverlayEv::React(text)),
        "gs-out-clip" => Some(OverlayEv::Clip),
        "gs-out-close" => Some(OverlayEv::Close),
        "gs-out-draw" => {
            let pts: Vec<(f32, f32)> = text
                .split(';')
                .filter_map(|p| {
                    let (x, y) = p.split_once(',')?;
                    let (x, y) = (x.parse::<f32>().ok()?, y.parse::<f32>().ok()?);
                    ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some((x, y))
                })
                .take(crate::control::MAX_STROKE)
                .collect();
            (pts.len() >= 2).then_some(OverlayEv::Draw(pts))
        }
        "gs-out-ping" => {
            let (x, y) = (text.parse::<f32>().ok()?, args.get(2)?.as_str()?.parse::<f32>().ok()?);
            ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some(OverlayEv::Ping(x, y))
        }
        _ => None,
    }
}

pub async fn open_ipc(pipe: &str) -> Option<tokio::net::windows::named_pipe::NamedPipeClient> {
    for _ in 0..50 {
        if let Ok(c) = ClientOptions::new().open(pipe) {
            return Some(c);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

/// Ponte simples entre o chat e uma janela do mpv (usada na pré-visualização do transmissor).
pub async fn overlay_bridge(
    pipe: String,
    mut osd_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    ev_tx: tokio::sync::mpsc::UnboundedSender<OverlayEv>,
) {
    let Some(client) = open_ipc(&pipe).await else { return };
    let (rd, mut wr) = tokio::io::split(client);
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(ev) = serde_json::from_str::<serde_json::Value>(&line).ok().as_ref().and_then(overlay_event) {
                let _ = ev_tx.send(ev);
            }
        }
    });
    let mut theme = String::new();
    let mut every = tokio::time::interval(Duration::from_millis(300));
    loop {
        let cmd = tokio::select! {
            c = osd_rx.recv() => match c {
                Some(c) => c,
                None => break,
            },
            _ = every.tick() => match theme_cmd(&mut theme) {
                Some(c) => c,
                None => continue,
            },
        };
        if wr.write_all(format!("{cmd}\n").as_bytes()).await.is_err() {
            break;
        }
    }
}

pub async fn run(o: ViewOpts, stop: impl Future<Output = ()>) -> Result<()> {
    state::view(|v| *v = state::ViewStatus::default());
    crate::clip::start();
    let r = tokio::select! {
        r = run_inner(o) => r,
        _ = stop => Ok(()),
    };
    crate::clip::stop();
    *OUT.lock().unwrap() = None;
    cleanup_osd_avatars();
    state::view(|v| {
        v.roster.clear();
        v.avatars.clear();
        v.chat.clear();
    });
    state::view(|v| {
        v.reconnecting = None;
        v.privacy = false;
        v.low = false;
    });
    match &r {
        Ok(()) => {
            let notice = state::view(|v| v.notice.clone());
            view_phase(ViewPhase::Idle, notice.unwrap_or_else(|| crate::i18n::t("Desconectado.").into()));
        }
        Err(e) => {
            log(crate::tr!("Erro: {e:#}", "Error: {e:#}"));
            view_phase(ViewPhase::Error, format!("{e:#}"));
        }
    }
    r
}

/// Erro que não adianta tentar de novo (senha errada, removido, entrada recusada).
#[derive(Debug)]
struct Fatal(String);

impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Fatal {}

fn is_fatal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Fatal>().is_some()
}

/// O transmissor encerrou a transmissão de propósito (botão "Parar"): não adianta reconectar.
#[derive(Debug)]
struct HostEnded;

impl std::fmt::Display for HostEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(crate::i18n::t("o transmissor encerrou a transmissão"))
    }
}

impl std::error::Error for HostEnded {}

/// Erro ao encerrar a conexão: códigos 1 (senha), 2 (removido) e 3 (recusado) são definitivos.
fn closed_error(e: quinn::ConnectionError) -> anyhow::Error {
    match e {
        quinn::ConnectionError::ApplicationClosed(c) => {
            let reason = String::from_utf8_lossy(&c.reason).to_string();
            // Código 5 (versões novas) ou o motivo enviado pelas versões antigas (código 0).
            if u64::from(c.error_code) == 5 || reason == "transmissao encerrada pelo host" {
                return anyhow!(HostEnded);
            }
            let why = crate::i18n::t_dyn(&reason);
            let msg = crate::tr!("o transmissor encerrou a conexão: {}", "the streamer closed the connection: {}", why);
            if matches!(u64::from(c.error_code), 1..=4) {
                anyhow!(Fatal(msg))
            } else {
                anyhow!(msg)
            }
        }
        e => anyhow!("{}", crate::tr!("conexão com o transmissor perdida: {e}", "connection to the streamer lost: {e}")),
    }
}

/// Conexão pronta (aprovada pelo transmissor), antes de começar a receber.
struct Joined {
    ep: quinn::Endpoint,
    conn: quinn::Connection,
    first: quinn::RecvStream,
    ctl: Option<(quinn::SendStream, quinn::RecvStream)>,
    /// Código da sala deste transmissor (para a lista de salas recentes).
    room_code: Option<String>,
    via: String,
}

/// Janela do vídeo (mpv). Sobrevive às reconexões: a imagem volta na mesma janela.
struct Player {
    child: tokio::process::Child,
    stdin: Arc<tokio::sync::Mutex<tokio::fs::File>>,
    /// Quanto cada quadro demora de quando chega até aparecer.
    clock: Arc<Mutex<sync::PlayerClock>>,
    osd_tx: tokio::sync::mpsc::UnboundedSender<String>,
    ev_rx: tokio::sync::mpsc::UnboundedReceiver<OverlayEv>,
    ipc: tokio::task::JoinHandle<()>,
    /// Avisado quando a pessoa fecha a janela (o mpv pode ficar preso e não terminar sozinho).
    closed: Arc<tokio::sync::Notify>,
}

/// Espera o player acabar. `true` = a pessoa fechou a janela; `false` = ele travou (a janela deve
/// voltar). Sem vídeo chegando o mpv não termina ao fechar no X: vale o aviso que ele manda antes.
async fn player_gone(child: &mut tokio::process::Child, closed: &tokio::sync::Notify) -> bool {
    tokio::select! {
        st = child.wait() => closed_by_user(&st),
        _ = closed.notified() => true,
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.ipc.abort();
    }
}

enum End {
    /// O usuário fechou a janela do vídeo.
    Closed,
    /// O transmissor encerrou a transmissão (botão "Parar").
    HostEnded,
    /// Não adianta reconectar.
    Fatal(anyhow::Error),
    /// A conexão caiu: tenta voltar.
    Lost(anyhow::Error),
}

async fn run_inner(o: ViewOpts) -> Result<()> {
    // Primeira vez assistindo: baixa o player de vídeo (mpv), como o FFmpeg de quem transmite.
    if o.mpv.is_none() && !crate::updater::mpv_present() && std::env::var("GAMESTREAM_MPV_ARGS").is_err() {
        view_phase(ViewPhase::Connecting, crate::i18n::t("Baixando o player de vídeo (só na primeira vez)..."));
        tokio::task::spawn_blocking(crate::updater::ensure_mpv).await??;
    }
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Outgoing>();
    *OUT.lock().unwrap() = Some(out_tx);
    let mut token: Option<String> = None;
    let mut player: Option<Player> = None;
    let mut lost_since: Option<std::time::Instant> = None;
    // O transmissor encerrou: espera até 1 minuto ele voltar (ex.: parou e começou de novo para
    // trocar algo) antes de desistir.
    let mut ended_since: Option<std::time::Instant> = None;
    let mut attempt = 0u32;
    let host_name = || state::view(|v| if v.host_name.is_empty() { v.peer.clone() } else { v.host_name.clone() });
    loop {
        let osd = player.as_ref().map(|p| p.osd_tx.clone());
        // Fechou a janela do vídeo enquanto o app reconectava: sai da sala na hora.
        let joining = connect(&o, token.as_deref(), lost_since.is_some(), osd.as_ref());
        let joined = match player.as_mut() {
            Some(p) => tokio::select! {
                r = joining => r,
                by_user = player_gone(&mut p.child, &p.closed) => {
                    if by_user {
                        log(crate::i18n::t("Janela de vídeo fechada."));
                        return Ok(());
                    }
                    player = None; // o player caiu: reconecta e abre outro
                    continue;
                }
            },
            None => joining.await,
        };
        let j = match joined {
            Ok(j) => j,
            Err(e) if lost_since.is_none() || is_fatal(&e) => return Err(e),
            Err(e) if e.downcast_ref::<HostEnded>().is_some() && ended_since.is_none() => {
                // Encerrou enquanto tentávamos voltar.
                let name = state::view(|v| if v.host_name.is_empty() { v.peer.clone() } else { v.host_name.clone() });
                let msg = crate::tr!("📴 {name} encerrou a transmissão.", "📴 {name} ended the stream.");
                log(&msg);
                state::view(|v| v.notice = Some(msg));
                return Ok(());
            }
            Err(e) => {
                if ended_since.is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
                    let name = host_name();
                    let msg = crate::tr!("📴 {name} encerrou a transmissão.", "📴 {name} ended the stream.");
                    log(&msg);
                    state::view(|v| v.notice = Some(msg));
                    return Ok(());
                }
                if lost_since.is_some_and(|t| t.elapsed() > Duration::from_secs(180)) {
                    bail!("{}", crate::tr!("não foi possível reconectar em 3 minutos: {e:#}", "could not reconnect within 3 minutes: {e:#}"));
                }
                attempt += 1;
                let text = if ended_since.is_some() {
                    let name = host_name();
                    crate::tr!(
                        "📴 {name} encerrou a transmissão. Esperando voltar (até 1 minuto)...",
                        "📴 {name} ended the stream. Waiting for it to come back (up to 1 minute)..."
                    )
                } else {
                    crate::tr!(
                        "Conexão perdida. Reconectando (tentativa {})...",
                        "Connection lost. Reconnecting (attempt {})...",
                        attempt
                    )
                };
                state::view(|v| v.reconnecting = Some(text.clone()));
                if let Some(p) = &player {
                    let _ = p.osd_tx.send(osd_status_cmd(&text));
                }
                let wait = Duration::from_secs((attempt as u64 * 2).min(5));
                match player.as_mut() {
                    Some(p) => {
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {}
                            by_user = player_gone(&mut p.child, &p.closed) => {
                                if by_user {
                                    log(crate::i18n::t("Janela de vídeo fechada."));
                                    return Ok(());
                                }
                                player = None;
                            }
                        }
                    }
                    None => tokio::time::sleep(wait).await,
                }
                continue;
            }
        };
        if lost_since.take().is_some() {
            log(crate::i18n::t("Reconectado."));
        }
        if ended_since.take().is_some() {
            log(crate::i18n::t("A transmissão voltou."));
        }
        attempt = 0;
        state::view(|v| v.reconnecting = None);
        match session(j, &o, &mut player, &mut out_rx, &mut token).await {
            End::Closed => return Ok(()),
            End::HostEnded => {
                // Espera até 1 minuto: se ele começar de novo na mesma sala, a imagem volta sozinha.
                let name = host_name();
                let text = crate::tr!(
                    "📴 {name} encerrou a transmissão. Esperando voltar (até 1 minuto)...",
                    "📴 {name} ended the stream. Waiting for it to come back (up to 1 minute)..."
                );
                log(&text);
                ended_since = Some(std::time::Instant::now());
                lost_since = Some(std::time::Instant::now());
                token = None; // a transmissão nova não conhece o token antigo
                state::view(|v| {
                    v.phase = ViewPhase::Connecting;
                    v.reconnecting = Some(text.clone());
                });
                if let Some(p) = &player {
                    let _ = p.osd_tx.send(osd_status_cmd(&text));
                }
                let wait = Duration::from_secs(3);
                match player.as_mut() {
                    Some(p) => {
                        if let Ok(by_user) = tokio::time::timeout(wait, player_gone(&mut p.child, &p.closed)).await {
                            if by_user {
                                log(crate::i18n::t("Janela de vídeo fechada."));
                                return Ok(());
                            }
                            player = None;
                        }
                    }
                    None => tokio::time::sleep(wait).await,
                }
                continue;
            }
            End::Fatal(e) => return Err(e),
            End::Lost(e) => {
                log(crate::tr!("{e:#}. Tentando reconectar...", "{e:#}. Trying to reconnect..."));
                lost_since = Some(std::time::Instant::now());
                let text = crate::i18n::t("Conexão perdida. Reconectando...").to_string();
                state::view(|v| {
                    v.phase = ViewPhase::Connecting;
                    v.reconnecting = Some(text.clone());
                });
                if let Some(p) = &player {
                    let _ = p.osd_tx.send(osd_status_cmd(&text));
                }
            }
        }
    }
}

/// Conecta (pelo código da sala ou pelo convite), envia a senha e o nome, e espera a aprovação.
async fn connect(
    o: &ViewOpts,
    token: Option<&str>,
    reconnecting: bool,
    osd: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
) -> Result<Joined> {
    // Na reconexão, mostra a etapa atual (no app e na janela do vídeo).
    let step = |text: String| {
        if reconnecting {
            state::view(|v| v.reconnecting = Some(text.clone()));
            if let Some(tx) = osd {
                let _ = tx.send(osd_status_cmd(&text));
            }
        }
    };
    if !reconnecting {
        view_phase(ViewPhase::Connecting, crate::i18n::t("Conectando..."));
    }
    // Este PC também precisa de uma sala, para o transmissor ter você nos amigos (só na primeira vez).
    let own_room = tokio::task::spawn_blocking(crate::notify::ensure_own_room);
    let (mut ep, sock) = net::client_bind()?;
    let local_port = ep.local_addr()?.port();
    // Endereço público deste socket, para a conexão direta (sem porta aberta em nenhum dos lados).
    let direct = sock.discover(Duration::from_millis(800)).await.addr.map(SocketAddr::from);
    let mut reply_addrs: Vec<SocketAddr> = invite::local_addrs(local_port)
        .into_iter()
        .filter(|(_, kind, _)| kind.is_internet())
        .map(|(a, _, _)| a)
        .collect();
    if let Some(a) = direct.filter(|a| !reply_addrs.contains(a)) {
        reply_addrs.push(a);
    }

    // Código de sala (ex.: KX7-92B): o servidor de encontro devolve o convite do transmissor e o avisa
    // para liberar a conexão. O código é conferido contra a identidade recebida e, da segunda vez em
    // diante, a identidade inteira (pins.rs).
    let server = crate::room::server();
    let mut room_notified = false;
    let room_code;
    let inv = if let Some(code) = crate::room::parse_code(&o.invite) {
        let server = server.clone().context(crate::i18n::t("servidor de encontro não configurado; use o convite GS-..."))?;
        log(crate::tr!("Procurando a sala {}...", "Looking up room {}...", crate::room::display(&code)));
        step(crate::tr!("Conexão perdida. Procurando a sala {}...", "Connection lost. Looking up room {}...", crate::room::display(&code)));
        let (s, c, r) = (server, code.clone(), reply_addrs.clone());
        let invite_text = tokio::task::spawn_blocking(move || crate::room::join(&s, &c, &r)).await??;
        let inv = invite::decode(&invite_text, net::DEFAULT_PORT).await?;
        let fp = inv.fingerprint.context(crate::i18n::t("convite inválido"))?;
        if crate::room::code_from_fp(&fp) != code {
            bail!(Fatal(crate::i18n::t("o convite recebido não corresponde ao código da sala").into()));
        }
        room_notified = true;
        room_code = Some(code);
        inv
    } else {
        let inv = invite::decode(&o.invite, net::DEFAULT_PORT).await?;
        room_code = inv.fingerprint.map(|fp| crate::room::code_from_fp(&fp));
        // Convite completo: avisa o transmissor pela sala dele (se estiver aberta), em segundo plano.
        if let (Some(server), Some(fp)) = (server.clone(), inv.fingerprint) {
            let (code, r) = (crate::room::code_from_fp(&fp), reply_addrs.clone());
            let ok = tokio::task::spawn_blocking(move || crate::room::join(&server, &code, &r).is_ok());
            room_notified = tokio::time::timeout(Duration::from_secs(3), ok).await.is_ok_and(|r| r.unwrap_or(false));
        }
        inv
    };
    // O código é curto: quem já foi assistido uma vez é reconhecido pela identidade inteira. Confere antes de
    // conectar e de mandar a senha.
    let known = crate::settings::known_hosts();
    if let (Some(code), Some(fp)) = (&room_code, &inv.fingerprint) {
        if !crate::pins::accepts(&known, code, fp) {
            let code = crate::room::display(code);
            bail!(Fatal(crate::tr!("por segurança, a conexão foi cancelada: a sala {code} respondeu com uma identidade diferente da que você já conhece (possível interceptação). Avise a pessoa por outro meio e não informe a senha",
                "for your safety, the connection was cancelled: room {code} answered with a different identity from the one you already know (possible interception). Tell the person another way and do not share the password")));
        }
    }
    if inv.fingerprint.is_none() && !reconnecting {
        log(crate::i18n::t("Aviso: conexão por IP direto, sem verificação da identidade do transmissor. Recomenda-se usar o convite GS-..."));
    }
    if room_notified {
        log(crate::i18n::t("[sala] transmissor avisado; liberando a conexão automaticamente."));
    }
    log(crate::tr!("Conectando ({} endereço(s))...", "Connecting ({} address(es))...", inv.addrs.len()));
    step(crate::i18n::t("Conexão perdida. Conectando de novo ao transmissor...").to_string());
    ep.set_default_client_config(net::client_config(inv.fingerprint)?);

    // Tenta todos os endereços em paralelo, repetindo a cada 2 s pela mesma porta local. Se a conexão
    // direta não responder, exibe o código de resposta: quando o transmissor o usa ("Liberar
    // espectador"), o firewall dele passa a aceitar estas tentativas (hole punching). Com a sala, a
    // liberação é pedida automaticamente pelo servidor (é a mesma coisa), então não há código.
    let reply_code = (!reply_addrs.is_empty() && !reconnecting && !room_notified).then(|| invite::encode_reply(&reply_addrs));
    let show_reply_after = Duration::from_secs(if room_notified { 10 } else { 3 });
    let wait_total = if reconnecting {
        15
    } else if inv.fingerprint.is_some() && reply_code.is_some() {
        180
    } else {
        8
    };
    let start = std::time::Instant::now();
    let mut tries = JoinSet::new();
    let mut next_round = tokio::time::Instant::now();
    let mut shown = false;
    let mut last_err: Option<anyhow::Error> = None;
    let conn = loop {
        if tokio::time::Instant::now() >= next_round {
            for a in inv.addrs.clone() {
                let ep = ep.clone();
                tries.spawn(async move {
                    let c = ep.connect(a, "gamestream")?.await?;
                    anyhow::Ok(c)
                });
            }
            next_round += Duration::from_secs(2);
        }
        if !shown && start.elapsed() >= show_reply_after {
            if let Some(code) = &reply_code {
                shown = true;
                log(crate::tr!("A conexão direta não respondeu. Envie este código de resposta ao transmissor \
                     (ele deve usar \"Liberar espectador\"):\n{code}", "The direct connection did not respond. Send this reply code to the streamer (they must use \"Allow viewer\"):\n{code}"
                ));
                state::view(|v| {
                    v.reply_code = Some(code.clone());
                    v.text = crate::i18n::t("Aguardando o transmissor liberar a conexão...").into();
                });
            }
        }
        if start.elapsed() >= Duration::from_secs(wait_total) {
            // Dá para saber por que não há caminho? Explica em vez de só "tempo esgotado".
            let mine: Vec<std::net::IpAddr> = invite::local_addrs(0).into_iter().map(|(a, _, _)| a.ip()).collect();
            if let Some(why) = invite::no_path(&inv.addrs, &mine) {
                bail!("{}", why.viewer_text());
            }
            if room_notified && inv.addrs.iter().any(|a| invite::kind_of(a.ip()) == Some(invite::AddrKind::PublicV4)) {
                bail!("{}", crate::i18n::t("A conexão direta não funcionou: a internet de um de vocês não permite. Peça para quem transmite ligar o UPnP no modem e começar a transmissão de novo, ou usem o Tailscale (gratuito)."));
            }
            let detail = last_err.map(|e| format!(" ({e:#})")).unwrap_or_default();
            bail!(
                "{}", crate::tr!("tempo de conexão esgotado{detail}. Verifique se a transmissão está ativa e se há um caminho de rede \
                 disponível (código de resposta, VPN, IPv6 ou porta aberta).", "connection timed out{detail}. Check that the stream is active and that a network path is available (reply code, VPN, IPv6 or open port)."
            ));
        }
        tokio::select! {
            r = tries.join_next(), if !tries.is_empty() => match r {
                Some(Ok(Ok(c))) => break c,
                Some(Ok(Err(e))) => last_err = Some(e),
                Some(Err(e)) => last_err = Some(e.into()),
                None => {}
            },
            _ = tokio::time::sleep_until(next_round) => {}
        }
    };
    state::view(|v| v.reply_code = None);
    tries.abort_all();

    // Sem convite (IP direto) não há como saber se é mesmo o host: não manda a senha às cegas.
    if inv.fingerprint.is_none() && o.password.is_some() {
        conn.close(0u32.into(), b"");
        bail!(Fatal(crate::i18n::t("por segurança, a senha só é enviada em conexões pelo convite GS-..., que verifica a identidade do transmissor").into()));
    }
    // A conexão provou que é mesmo essa identidade: guarda para as próximas vezes.
    if let (Some(code), Some(fp)) = (&room_code, &inv.fingerprint) {
        if let Err(e) = crate::pins::remember(&known, code, fp) {
            log(crate::tr!("[segurança] não consegui guardar a identidade desta sala: {e}", "[security] could not save this room's identity: {e}"));
        }
    }
    let mut auth = conn.open_uni().await?;
    auth.write_all(o.password.clone().unwrap_or_default().as_bytes()).await?;
    auth.finish()?;
    // Canal de controle: nome (e token de reconexão), chat, reações, apontar e desenhar.
    let ctl = match conn.open_bi().await {
        Ok((mut send, recv)) => {
            let _ = tokio::time::timeout(Duration::from_secs(5), own_room).await;
            let hello = serde_json::json!({
                "t": "hello",
                "name": crate::settings::nick(),
                "token": token,
                "v": env!("CARGO_PKG_VERSION"),
                "p": crate::control::PROTOCOL,
                "vk": inv.fingerprint.map(|fp| crate::control::viewer_key(&fp)),
                "room": crate::room::own_code(),
                "avatar": crate::avatar::load().map(|a| crate::avatar::to_b64(&a)),
            });
            match crate::control::send(&mut send, &hello).await {
                Ok(()) => Some((send, recv)),
                Err(_) => None,
            }
        }
        Err(_) => None,
    };
    let via = conn.remote_address().ip().to_canonical().to_string();
    let code = net::peer_security_code(&conn).unwrap_or_else(|| "?".into());
    let verified = inv.fingerprint.is_some();
    log(crate::tr!("Conectado a {via} (criptografado, {}). Código de segurança do transmissor: {code}", "Connected to {via} (encrypted, {}). Streamer security code: {code}",
        if verified { crate::i18n::t("identidade verificada pelo convite") } else { crate::i18n::t("identidade não verificada") }
    ));
    state::view(|v| {
        if !reconnecting {
            v.text = crate::i18n::t("Aguardando aprovação do transmissor...").into();
        }
        v.peer = via.clone();
        v.code = code.clone();
        v.verified = verified;
        v.reply_code = None;
    });
    // O primeiro fluxo só chega quando o transmissor aprova a entrada (sala de espera). Se ele
    // reiniciou a transmissão, quem volta passa de novo pela sala de espera.
    step(crate::i18n::t("Reconectado ao transmissor; aguardando ele aprovar a sua volta (sala de espera)...").to_string());
    let first = conn.accept_uni().await.map_err(closed_error)?;
    Ok(Joined { ep, conn, first, ctl, room_code, via })
}

/// Entrada do player com um buffer mínimo: o vídeo que espera fica na nossa fila (sync::Feed), que sabe
/// pular o atraso, e não escondido dentro do pipe (o normal guarda 64 KB, até 0,2 s de vídeo).
fn small_pipe() -> Result<(Stdio, tokio::fs::File)> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::{Foundation::HANDLE, System::Pipes::CreatePipe};
    let (mut r, mut w) = (HANDLE::default(), HANDLE::default());
    // SAFETY: CreatePipe devolve dois identificadores novos, que passam a ser só nossos.
    unsafe {
        CreatePipe(&mut r, &mut w, None, 4096)?;
        let (r, w) = (OwnedHandle::from_raw_handle(r.0), OwnedHandle::from_raw_handle(w.0));
        Ok((Stdio::from(r), tokio::fs::File::from_std(w.into())))
    }
}

/// Inicia a janela do vídeo (mpv) e a ponte de controle (volume, estatísticas, chat).
fn start_player(o: &ViewOpts, via: &str) -> Result<Player> {
    let pipe = format!(r"\\.\pipe\gamestream-mpv-{}", std::process::id());
    let mpv = find_mpv(o.mpv.clone());
    let (input, stdin) = small_pipe()?;
    let child = Command::new(&mpv)
        .args(mpv_args("viewer", &format!("GameStream - {via}"), Some(&pipe)))
        .stdin(input)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| crate::tr!("player não encontrado ({}). O mpv.exe deve estar na mesma pasta do gamestream.exe", "player not found ({}). mpv.exe must be in the same folder as gamestream.exe", mpv.display()))?;
    let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
    let clock = Arc::new(Mutex::new(sync::PlayerClock::default()));
    let (osd_tx, osd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
    let closed = Arc::new(tokio::sync::Notify::new());
    let on_close = closed.clone();
    let shown = clock.clone();
    let ipc = tokio::spawn(async move { mpv_control(&pipe, osd_rx, ev_tx, on_close, shown).await });
    Ok(Player { child, stdin, clock, osd_tx, ev_rx, ipc, closed })
}

async fn session(
    j: Joined,
    o: &ViewOpts,
    player: &mut Option<Player>,
    out_rx: &mut tokio::sync::mpsc::UnboundedReceiver<Outgoing>,
    token: &mut Option<String>,
) -> End {
    let Joined { ep, conn, first, ctl, room_code, via } = j;
    state::view(|v| {
        v.phase = ViewPhase::Connected;
        v.text = crate::i18n::t("Conectado").into();
        v.has_control = false;
    });
    if let Some(st) = player.as_mut().and_then(|p| p.child.try_wait().transpose()) {
        if closed_by_user(&st) {
            log(crate::i18n::t("Janela de vídeo fechada."));
            conn.close(0u32.into(), b"desconectado");
            return End::Closed;
        }
        *player = None; // o player caiu durante a reconexão: abre outro
    }
    if player.is_none() {
        match start_player(o, &via) {
            Ok(p) => *player = Some(p),
            Err(e) => return End::Fatal(e),
        }
    }
    let p = player.as_mut().unwrap();
    let _ = p.osd_tx.send(osd_status_cmd(""));
    let mut end = run_session(&conn, first, ctl, room_code, p, out_rx, token, o).await;
    // Fechar a janela do vídeo (X, Alt+F4) também derruba o envio do vídeo para ela, e esse erro pode
    // chegar antes do aviso de que o player terminou: não é queda de conexão, é a pessoa saindo.
    if matches!(end, End::Lost(_)) && conn.close_reason().is_none() {
        if let Ok(true) = tokio::time::timeout(Duration::from_secs(2), player_gone(&mut p.child, &p.closed)).await {
            log(crate::i18n::t("Janela de vídeo fechada."));
            end = End::Closed;
        }
    }
    conn.close(0u32.into(), b"desconectado");
    let _ = tokio::time::timeout(Duration::from_secs(1), ep.wait_idle()).await;
    end
}

/// O player terminou porque a pessoa fechou a janela (e não porque ele travou: nesse caso o Windows
/// devolve um código de exceção, negativo, e a janela deve voltar sozinha).
fn closed_by_user(st: &std::io::Result<std::process::ExitStatus>) -> bool {
    st.as_ref().ok().and_then(|s| s.code()).is_some_and(|c| c >= 0)
}

/// Evento do canal de controle (lido numa tarefa separada).
enum CtlEv {
    Msg(serde_json::Value),
    Closed,
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    conn: &quinn::Connection,
    first: quinn::RecvStream,
    ctl: Option<(quinn::SendStream, quinn::RecvStream)>,
    room_code: Option<String>,
    p: &mut Player,
    out_rx: &mut tokio::sync::mpsc::UnboundedReceiver<Outgoing>,
    token: &mut Option<String>,
    o: &ViewOpts,
) -> End {
    let mut tasks: JoinSet<Result<()>> = JoinSet::new();
    let frames = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    // Soma dos quadrados (f32 em bits u64 via acumulação inteira) e nº de amostras de áudio recebidas.
    let audio_sq = Arc::new(AtomicU64::new(0));
    let audio_n = Arc::new(AtomicU64::new(0));
    // Maior espera (ms) por vídeo da rede e maior demora do player para aceitar, no último segundo.
    let (wait_ms, player_ms) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let skipped = Arc::new(AtomicU64::new(0));
    let mut worst = Worst::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut last_frames, mut last_bytes, mut last_t) = (0u64, 0u64, std::time::Instant::now());
    let mut log_tick: u64 = 0;
    let mut pending_first = Some(first);
    let mut have_video = false;
    let connected_at = std::time::Instant::now();
    state::view(|s| {
        s.host_version = None;
        s.stats.host_lag = None;
    });
    audio::set_sound_target(None);
    crate::clip::connected(room_code.clone());

    // Canal de controle: leitura numa tarefa (para não perder mensagens no select), escrita aqui.
    let (ctl_tx, mut ctl_rx) = tokio::sync::mpsc::unbounded_channel::<CtlEv>();
    let mut ctl_send = None;
    let mut reader_task = None;
    if let Some((send, recv)) = ctl {
        ctl_send = Some(send);
        reader_task = Some(tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(recv).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if let Ok(v) = serde_json::from_str(&l) {
                    if ctl_tx.send(CtlEv::Msg(v)).is_err() {
                        return;
                    }
                }
            }
            let _ = ctl_tx.send(CtlEv::Closed);
        }));
    }
    struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                h.abort();
            }
        }
    }
    let _reader_guard = AbortOnDrop(reader_task);

    let mut pending_out: Vec<serde_json::Value> = Vec::new();

    let result = loop {
        // Mensagens para o transmissor (chat, reações, apontar, desenhar).
        if !pending_out.is_empty() {
            if let Some(send) = ctl_send.as_mut() {
                for m in pending_out.drain(..) {
                    if crate::control::send(send, &m).await.is_err() {
                        break;
                    }
                }
            } else {
                pending_out.clear();
            }
        }
        let mut st = if let Some(s) = pending_first.take() {
            s
        } else {
            tokio::select! {
                st = conn.accept_uni() => match st {
                    Ok(s) => s,
                    Err(e) => {
                        let e = closed_error(e);
                        break if e.downcast_ref::<HostEnded>().is_some() {
                            End::HostEnded
                        } else if is_fatal(&e) {
                            End::Fatal(e)
                        } else {
                            End::Lost(e)
                        };
                    }
                },
                Some(r) = tasks.join_next() => {
                    match r {
                        Ok(Ok(())) => continue,
                        Ok(Err(e)) => break End::Lost(anyhow!("{}", crate::tr!("transmissão interrompida: {e:#}", "stream interrupted: {e:#}"))),
                        Err(e) => break End::Lost(e.into()),
                    }
                }
                by_user = player_gone(&mut p.child, &p.closed) => {
                    if by_user {
                        log(crate::i18n::t("Janela de vídeo fechada."));
                        break End::Closed;
                    }
                    break End::Lost(anyhow!("{}", crate::tr!("o player de vídeo parou", "the video player stopped")));
                }
                ev = ctl_rx.recv() => {
                    match ev {
                        Some(CtlEv::Msg(v)) => {
                            match v["t"].as_str().unwrap_or("") {
                                "welcome" => {
                                    let host = crate::control::clean_name(v["host"].as_str().unwrap_or(""));
                                    if let Some(t) = v["token"].as_str() {
                                        *token = Some(t.chars().take(64).collect());
                                    }
                                    let you: String = v["you"].as_str().unwrap_or("").chars().take(16).collect();
                                    let hv: String = v["v"].as_str().unwrap_or("?").chars().take(16).collect();
                                    if v["p"].as_u64().unwrap_or(1) < crate::control::MIN_PROTOCOL as u64 {
                                        break End::Fatal(anyhow!(Fatal(crate::tr!(
                                            "o transmissor usa a versão {hv}, antiga demais para esta. Peça para ele abrir o GameStream de novo para atualizar.",
                                            "the streamer uses version {hv}, too old for this one. Ask them to reopen GameStream to update.",
                                        ))));
                                    }
                                    state::view(|s| {
                                        s.host_name = host.clone();
                                        s.has_control = true;
                                        s.my_id = you;
                                        s.host_version = Some(hv);
                                        s.privacy = false; // o transmissor reenvia se ainda estiver ligado
                                    });
                                    let _ = p.osd_tx.send(osd_privacy_cmd(false, &host));
                                    // O seu ajuste de imagem (o do transmissor chega logo depois, se houver).
                                    for c in effective_image().mpv_cmds() {
                                        let _ = p.osd_tx.send(c);
                                    }
                                    if let Some(code) = &room_code {
                                        let name = if host.is_empty() { state::view(|s| s.peer.clone()) } else { host.clone() };
                                        crate::settings::add_recent(code, &name);
                                    }
                                }
                                "ping" | "draw" => {
                                    if let Some(m) = crate::control::ChatMsg::from_json(&v) {
                                        let _ = p.osd_tx.send(osd_chat_cmd(&m));
                                    }
                                }
                                "image" => {
                                    let img = crate::control::Image::from_json(&v);
                                    state::view(|s| s.host_image = img);
                                    for c in effective_image().mpv_cmds() {
                                        let _ = p.osd_tx.send(c);
                                    }
                                }
                                "privacy" => {
                                    let on = v["on"] == true;
                                    let host = state::view(|s| {
                                        s.privacy = on;
                                        s.host_name.clone()
                                    });
                                    let _ = p.osd_tx.send(osd_privacy_cmd(on, &host));
                                    if on {
                                        log(crate::tr!("[transmissor] {host} ligou o modo privacidade (volta já).", "[streamer] {host} turned on privacy mode (be right back)."));
                                    } else {
                                        log(crate::tr!("[transmissor] {host} voltou.", "[streamer] {host} is back."));
                                    }
                                }
                                "quality" => {
                                    let low = v["low"] == true;
                                    if state::view(|s| std::mem::replace(&mut s.low, low)) != low {
                                        if low {
                                            log(crate::i18n::t("[qualidade] sua conexão está mais fraca que a dos outros: recebendo a versão leve (720p, 30 FPS) para não travar."));
                                        } else {
                                            log(crate::i18n::t("[qualidade] conexão estável: voltou para a qualidade normal."));
                                        }
                                    }
                                }
                                "chat" | "react" => {
                                    if let Some(m) = crate::control::ChatMsg::from_json(&v) {
                                        if m.react {
                                            log(format!("[chat] {} {}", m.from, m.text));
                                        } else {
                                            log(format!("[chat] {}: {}", m.from, m.text));
                                        }
                                        let _ = p.osd_tx.send(osd_chat_cmd(&m));
                                        if !m.react && state::view(|s| s.my_id != m.id) {
                                            crate::sounds::play(crate::sounds::Sound::Chat);
                                        }
                                        state::view(|s| state::push_chat(&mut s.chat, m));
                                    }
                                }
                                "roster" => {
                                    let list: Vec<state::Member> = v["list"]
                                        .as_array()
                                        .map(|a| {
                                            a.iter()
                                                .take(64)
                                                .map(|m| state::Member {
                                                    id: m["id"].as_str().unwrap_or("").chars().take(16).collect(),
                                                    name: crate::control::clean_name(m["name"].as_str().unwrap_or("")),
                                                    host: m["host"].as_bool() == Some(true),

                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let names: Vec<&str> = list.iter().map(|m| m.name.as_str()).collect();
                                    let before = state::view(|s| s.roster.len());
                                    if state::view(|s| s.roster.iter().map(|m| m.name.as_str()).collect::<Vec<_>>() != names) {
                                        log(crate::tr!("[sala] {} na sala: {}", "[room] {} in the room: {}", names.len(), names.join(", ")));
                                    }
                                    if before > 0 && names.len() > before {
                                        crate::sounds::play(crate::sounds::Sound::Join);
                                    }
                                    let cmd = state::view(|s| {
                                        s.avatars.retain(|id, _| list.iter().any(|m| &m.id == id));
                                        s.roster = list;
                                        members_osd_cmd(&s.roster, &s.avatars)
                                    });
                                    let _ = p.osd_tx.send(cmd);
                                }
                                "avatar" => {
                                    let id: String = v["id"].as_str().unwrap_or("").chars().take(16).collect();
                                    if let Some(png) = v["png"].as_str().and_then(crate::avatar::from_b64) {
                                        if let (true, Some(code)) = (id == "h", &room_code) {
                                            crate::settings::save_recent_avatar(code, &png);
                                        }
                                        let cmd = state::view(|s| {
                                            if s.avatars.len() < 64 {
                                                s.avatars.insert(id, png);
                                            }
                                            members_osd_cmd(&s.roster, &s.avatars)
                                        });
                                        let _ = p.osd_tx.send(cmd);
                                    }
                                }
                                "notice" => {
                                    if let Some(t) = v["text"].as_str() {
                                        log(format!("[{}] {}", crate::i18n::t("transmissor"), crate::i18n::t_dyn(t)));
                                    }
                                }
                                _ => {}
                            }
                        }
                        Some(CtlEv::Closed) | None => {}
                    }
                    continue;
                }
                m = out_rx.recv() => {
                    if let Some(m) = m {
                        let v = match m {
                            Outgoing::Chat(text) => serde_json::json!({ "t": "chat", "text": text }),
                            Outgoing::ApplyImage => {
                                for c in effective_image().mpv_cmds() {
                                    let _ = p.osd_tx.send(c);
                                }
                                continue;
                            }
                            Outgoing::Toast(text) => {
                                let _ = p.osd_tx.send(serde_json::json!({ "command": ["show-text", text.replace('$', ""), 2500] }).to_string());
                                continue;
                            }
                            Outgoing::Draw(pts) => {
                                let pts: Vec<[f32; 2]> = pts.iter().map(|&(x, y)| [x, y]).collect();
                                serde_json::json!({ "t": "draw", "pts": pts })
                            }
                            Outgoing::React(r) => serde_json::json!({ "t": "react", "r": r }),
                        };
                        if ctl_send.is_none() {
                            log(crate::i18n::t("O transmissor usa uma versão sem chat. Peça para ele atualizar o GameStream."));
                        }
                        pending_out.push(v);
                    }
                    continue;
                }
                ev = p.ev_rx.recv() => {
                    match ev {
                        Some(OverlayEv::Chat(t)) => if let Some(t) = crate::control::clean_text(&t) { pending_out.push(serde_json::json!({ "t": "chat", "text": t })) },
                        Some(OverlayEv::React(r)) => if let Some(r) = crate::control::clean_react(&r) { pending_out.push(serde_json::json!({ "t": "react", "r": r })) },
                        Some(OverlayEv::Clip) => crate::clip::save(),
                        Some(OverlayEv::Close) => {} // tratado em `player_gone`
                        Some(OverlayEv::Ping(x, y)) => pending_out.push(serde_json::json!({ "t": "ping", "x": x, "y": y })),
                        Some(OverlayEv::Draw(pts)) => {
                            let pts: Vec<[f32; 2]> = pts.iter().map(|&(x, y)| [x, y]).collect();
                            pending_out.push(serde_json::json!({ "t": "draw", "pts": pts }));
                        }
                        None => {}
                    }
                    continue;
                }
                _ = tick.tick() => {
                    let (f, b) = (frames.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed));
                    let dt = last_t.elapsed().as_secs_f64().max(0.2);
                    let ping = conn.stats().path.rtt.as_millis() as u32;
                    let (sq, n) = (audio_sq.swap(0, Ordering::Relaxed), audio_n.swap(0, Ordering::Relaxed));
                    let audio_db = (n > 0).then(|| {
                        let rms = (((sq as f64) * 256.0) / n as f64).sqrt() / 32768.0;
                        if rms > 0.0 { (20.0 * rms.log10()).max(-90.0) as f32 } else { -90.0 }
                    });
                    if connected_at.elapsed() > Duration::from_secs(5) && state::view(|s| s.host_version.is_none()) {
                        log(crate::i18n::t("O transmissor usa uma versão antiga do GameStream: chat e lista da sala ficam indisponíveis. Peça para ele abrir o app de novo para atualizar."));
                        state::view(|s| s.host_version = Some(String::new()));
                    }
                    log_tick += 1;
                    let s = state::view(|v| v.stats.clone());
                    // O primeiro segundo é a conexão começando.
                    let (w, pl) = (wait_ms.swap(0, Ordering::Relaxed), player_ms.swap(0, Ordering::Relaxed));
                    if log_tick > 1 {
                        worst.second(&Second {
                            fps: ((f - last_frames) as f64 / dt).round() as u32,
                            wait: w as u32,
                            player: pl as u32,
                            host_pause: s.host_pause,
                            mbps: (b - last_bytes) as f64 * 8.0 / 1e6 / dt,
                            loss: s.loss,
                        }, crate::logfile::clock());
                    }
                    // O som espera o que a imagem demora (captura e compressão lá, player e tela aqui).
                    let screen = p.clock.lock().unwrap().lag(std::time::Instant::now());
                    let sound = screen.map(|ms| sync::sound_target(s.host_lag, ms, s.fps));
                    audio::set_sound_target(sound);
                    if log_tick % 60 == 0 {
                        let sync = screen.zip(sound).map(|(img, want)| format!(
                            " | sincronia: imagem {img:.0} ms (transmissor {}), som {} de {want:.0} ms, {} quadro(s) pulado(s)",
                            s.host_lag.map_or("sem medida".into(), |l| format!("{l:+} ms")),
                            audio::sound_now(),
                            skipped.swap(0, Ordering::Relaxed),
                        )).unwrap_or_default();
                        crate::logfile::write(&format!(
                            "[resumo] ping {} ms, {} FPS, perda {:.1}%, {:.1} Mbps (alvo {} Mbps){}{}{sync}",
                            ping,
                            ((f - last_frames) as f64 / dt).round(),
                            s.loss,
                            (b - last_bytes) as f64 * 8.0 / 1e6 / dt,
                            s.target,
                            if state::view(|v| v.low) { ", versão leve" } else { "" },
                            std::mem::take(&mut worst).text()
                        ));
                    }
                    state::view(|v| {
                        v.stats.audio_db = audio_db;
                        v.stats.fps = ((f - last_frames) as f64 / dt).round() as u32;
                        v.stats.mbps = (b - last_bytes) as f64 * 8.0 / 1e6 / dt;
                        v.stats.ping_ms = ping;
                        let s = state::Sample { ping: ping as f32, loss: v.stats.loss as f32, mbps: v.stats.mbps as f32, fps: v.stats.fps as f32 };
                        state::push_sample(&mut v.history, s);
                    });
                    (last_frames, last_bytes, last_t) = (f, b, std::time::Instant::now());
                    continue;
                }
            }
        };
        let mut kind = [0u8; 1];
        if let Err(e) = st.read_exact(&mut kind).await {
            break End::Lost(e.into());
        }
        match kind[0] {
            net::STREAM_VIDEO => {
                if have_video {
                    break End::Lost(anyhow!(crate::i18n::t("o transmissor enviou dois fluxos de vídeo")));
                }
                have_video = true;
                let (frames, bytes, stdin, clock) = (frames.clone(), bytes.clone(), p.stdin.clone(), p.clock.clone());
                let (wait_ms, player_ms, skipped) = (wait_ms.clone(), player_ms.clone(), skipped.clone());
                tasks.spawn(async move {
                    // Rede e player separados: um player parado não segura a leitura, e a fila sabe pular o atraso.
                    let (feed, news) = (Mutex::new(sync::Feed::default()), tokio::sync::Notify::new());
                    let read = async {
                        let mut buf = Vec::new();
                        let mut count = sync::FrameCounter::default();
                        let mut t = std::time::Instant::now();
                        while net::read_msg(&mut st, &mut buf).await? {
                            let now = std::time::Instant::now();
                            wait_ms.fetch_max((now - t).as_millis() as u64, Ordering::Relaxed);
                            t = now;
                            frames.fetch_add(count.count(&buf), Ordering::Relaxed);
                            bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
                            crate::clip::video(&buf);
                            let mut f = feed.lock().unwrap();
                            let key = crate::host::find_vps(&buf);
                            f.push(std::mem::take(&mut buf), key, now);
                            skipped.fetch_add(f.take_skipped(), Ordering::Relaxed);
                            drop(f);
                            news.notify_one();
                        }
                        Err(anyhow!(crate::i18n::t("o vídeo parou de chegar")))
                    };
                    let write = async {
                        let mut pipe_in = stdin.lock().await;
                        loop {
                            let next = feed.lock().unwrap().pop();
                            let Some((at, data)) = next else {
                                news.notified().await;
                                continue;
                            };
                            let t = std::time::Instant::now();
                            clock.lock().unwrap().wrote(&data, at);
                            pipe_in.write_all(&data).await?;
                            pipe_in.flush().await?;
                            let took = t.elapsed();
                            clock.lock().unwrap().accepted(took);
                            player_ms.fetch_max(took.as_millis() as u64, Ordering::Relaxed);
                        }
                        #[allow(unreachable_code)]
                        anyhow::Ok(())
                    };
                    tokio::select! {
                        r = read => r,
                        r = write => r,
                    }
                });
            }
            net::STREAM_CAM => {
                // Câmera de alguém numa versão antiga (até a v0.9.23): lê e descarta (largar o canal
                // poderia parecer um erro para o transmissor).
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut st, &mut tokio::io::sink()).await;
                });
            }
            net::STREAM_STATS => {
                tasks.spawn(async move {
                    let mut lines = tokio::io::BufReader::new(st).lines();
                    while let Some(l) = lines.next_line().await? {
                        let mut loss = None;
                        let mut target = None;
                        let mut pause = None;
                        let mut lag = None;
                        for kv in l.split(';') {
                            match kv.split_once('=') {
                                Some(("loss", v)) => loss = v.parse::<f64>().ok(),
                                Some(("target", v)) => target = v.parse::<u32>().ok(),
                                Some(("pause", v)) => pause = v.parse::<u32>().ok(),
                                Some(("lag", v)) => lag = v.parse::<i32>().ok(),
                                _ => {}
                            }
                        }
                        state::view(|v| {
                            if let Some(x) = loss { v.stats.loss = x; }
                            if let Some(x) = target { v.stats.target = x; }
                            if let Some(x) = pause { v.stats.host_pause = x; }
                            if lag.is_some() { v.stats.host_lag = lag; }
                        });
                    }
                    anyhow::Ok(())
                });
            }
            net::STREAM_AUDIO => {
                let mut hdr = [0u8; 6];
                if let Err(e) = st.read_exact(&mut hdr).await {
                    break End::Lost(e.into());
                }
                let rate = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let ch = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
                match audio::start_player(rate, ch, o.audio_device.clone()) {
                    Ok(mut player) => {
                        let (asq, an) = (audio_sq.clone(), audio_n.clone());
                        tasks.spawn(async move {
                            let mut buf = Vec::new();
                            while net::read_msg(&mut st, &mut buf).await? {
                                let mut sq = 0u64;
                                for c in buf.chunks_exact(2) {
                                    let v = i16::from_le_bytes([c[0], c[1]]) as i64;
                                    sq += (v * v) as u64;
                                }
                                asq.fetch_add(sq >> 8, Ordering::Relaxed);
                                an.fetch_add((buf.len() / 2) as u64, Ordering::Relaxed);
                                player.push(&buf);
                                crate::clip::audio(bytes::Bytes::copy_from_slice(&buf), rate, ch);
                            }
                            anyhow::Ok(())
                        });
                    }
                    Err(e) => log(crate::tr!("Áudio indisponível: {e:#}", "Audio unavailable: {e:#}")),
                }
            }
            net::STREAM_AUDIO_OPUS => {
                let mut hdr = [0u8; 6];
                if let Err(e) = st.read_exact(&mut hdr).await {
                    break End::Lost(e.into());
                }
                let rate = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let ch = u16::from_le_bytes(hdr[4..6].try_into().unwrap());
                let channels = if ch == 1 { opus::Channels::Mono } else { opus::Channels::Stereo };
                match (opus::Decoder::new(rate, channels), audio::start_player(rate, ch, o.audio_device.clone())) {
                    (Ok(mut dec), Ok(mut player)) => {
                        let (asq, an) = (audio_sq.clone(), audio_n.clone());
                        tasks.spawn(async move {
                            let mut buf = Vec::new();
                            let mut pcm = vec![0f32; 5760 * ch.max(1) as usize];
                            while net::read_msg(&mut st, &mut buf).await? {
                                if let Ok(n) = dec.decode_float(&buf, &mut pcm, false) {
                                    let s = &pcm[..n * ch.max(1) as usize];
                                    let sq: f64 = s.iter().map(|x| (*x as f64 * 32767.0).powi(2)).sum();
                                    asq.fetch_add((sq as u64) >> 8, Ordering::Relaxed);
                                    an.fetch_add(s.len() as u64, Ordering::Relaxed);
                                    player.push_f32(s);
                                    let i16s: Vec<u8> = s.iter().flat_map(|x| ((x.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()).collect();
                                    crate::clip::audio(i16s.into(), rate, ch);
                                }
                            }
                            anyhow::Ok(())
                        });
                    }
                    (Err(e), _) => log(crate::tr!("Áudio indisponível: {e:#}", "Audio unavailable: {e:#}")),
                    (_, Err(e)) => log(crate::tr!("Áudio indisponível: {e:#}", "Audio unavailable: {e:#}")),
                }
            }
            k => log(crate::tr!("fluxo desconhecido: {k}", "unknown stream: {k}")),
        }
    };
    tasks.abort_all();
    result
}

/// O que aconteceu em um segundo da transmissão recebida.
struct Second {
    fps: u32,
    /// Maior espera (ms) por vídeo da rede.
    wait: u32,
    /// Maior demora (ms) do player para aceitar o vídeo.
    player: u32,
    /// Maior pausa (ms) do encoder de quem transmite.
    host_pause: u32,
    mbps: f64,
    loss: f64,
}

/// O pior de cada minuto, para o arquivo de log mostrar os trancos (e de quem são) que a média esconde.
#[derive(Default)]
struct Worst {
    /// (maior espera, hora, FPS naquele segundo, pausa do encoder perto dela)
    wait: Option<(u32, String, u32, u32)>,
    player: u32,
    peak_mbps: f64,
    loss: f64,
    last_pause: u32,
    /// O pior momento foi o segundo anterior (a pausa do encoder pode ser avisada só agora).
    fresh: bool,
}

impl Worst {
    fn second(&mut self, s: &Second, clock: String) {
        // O aviso do transmissor chega a cada segundo, fora de compasso: vale o deste ou o do vizinho.
        let pause = s.host_pause.max(self.last_pause);
        self.last_pause = s.host_pause;
        match &mut self.wait {
            Some(w) if w.0 >= s.wait => {
                if self.fresh {
                    w.3 = w.3.max(s.host_pause);
                }
                self.fresh = false;
            }
            w => {
                *w = Some((s.wait, clock, s.fps, pause));
                self.fresh = true;
            }
        }
        self.player = self.player.max(s.player);
        self.peak_mbps = self.peak_mbps.max(s.mbps);
        self.loss = self.loss.max(s.loss);
    }

    fn text(&self) -> String {
        let Some((wait, clock, fps, pause)) = &self.wait else { return String::new() };
        format!(
            " | pior: {wait} ms sem vídeo às {clock} ({fps} FPS; encoder do transmissor parou {pause} ms), player {} ms, pico {:.1} Mbps, perda máx. {:.1}%",
            self.player, self.peak_mbps, self.loss
        )
    }
}

/// Identificam as respostas do mpv às nossas perguntas.
const ASK_TIME: u64 = 71;
const ASK_FPS: u64 = 72;

/// Sincroniza volume/mudo/janela entre o app e o painel dentro do mpv (IPC, JSON por linha).
/// Nunca termina enquanto funcionar; se o pipe falhar, fica parado sem derrubar a conexão.
async fn mpv_control(
    pipe: &str,
    mut osd_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    ev_tx: tokio::sync::mpsc::UnboundedSender<OverlayEv>,
    closed: Arc<tokio::sync::Notify>,
    clock: Arc<Mutex<sync::PlayerClock>>,
) {
    let client = {
        let mut tries = 0;
        loop {
            match ClientOptions::new().open(pipe) {
                Ok(c) => break c,
                Err(_) if tries < 50 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => {
                    log(crate::tr!("[player] controles indisponíveis: {e}", "[player] controls unavailable: {e}"));
                    return std::future::pending().await;
                }
            }
        }
    };
    let (rd, mut wr) = tokio::io::split(client);

    // O que o mpv já sabe. Compartilhado com o leitor para não devolver ao mpv o que veio dele.
    let synced = Arc::new(Mutex::new(None::<ViewCtl>));

    // Leitor: mudanças feitas no painel do vídeo → app (áudio + interface).
    {
        let synced = synced.clone();
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(rd).lines();
            let mut fps = 25.0; // o player numera os quadros como se fossem 25 por segundo
            while let Ok(Some(line)) = lines.next_line().await {
                let now = std::time::Instant::now();
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                match (v["request_id"].as_u64(), v["data"].as_f64()) {
                    (Some(ASK_FPS), Some(f)) if f > 0.0 => fps = f,
                    (Some(ASK_TIME), Some(t)) if t >= 0.0 => clock.lock().unwrap().shown((t * fps).round() as u64, now),
                    _ => {}
                }
                if let Some(ev) = overlay_event(&v) {
                    if matches!(ev, OverlayEv::Close) {
                        closed.notify_one();
                    } else {
                        let _ = ev_tx.send(ev);
                    }
                    continue;
                }
                if v["event"] != "property-change" {
                    continue;
                }
                let mut ctl = state::VIEW_CTL.lock().unwrap();
                match (v["name"].as_str(), &v["data"]) {
                    (Some("user-data/gs/volume"), d) if d.is_number() => {
                        ctl.volume = d.as_f64().unwrap_or(1.0) as f32;
                        audio::set_volume(ctl.volume);
                    }
                    (Some("user-data/gs/muted"), d) if d.is_boolean() => {
                        ctl.muted = d.as_bool().unwrap_or(false);
                        audio::set_muted(ctl.muted);
                    }
                    _ => continue,
                }
                let mut s = synced.lock().unwrap();
                if let Some(s) = s.as_mut() {
                    s.volume = ctl.volume;
                    s.muted = ctl.muted;
                }
            }
        });
    }

    let observe = [
        r#"{"command":["observe_property",1,"user-data/gs/volume"]}"#,
        r#"{"command":["observe_property",2,"user-data/gs/muted"]}"#,
    ];
    for cmd in observe {
        if wr.write_all(format!("{cmd}\n").as_bytes()).await.is_err() {
            return std::future::pending().await;
        }
    }

    // Escritor: mudanças feitas no app → mpv.
    let mut last_stats = String::new();
    let mut theme = String::new();
    let mut round = 0u32;
    loop {
        // Qual quadro está na tela agora? (20 vezes por segundo, para medir o atraso da imagem)
        let mut ask = format!("{{\"command\":[\"get_property\",\"time-pos\"],\"request_id\":{ASK_TIME}}}\n");
        if round % 40 == 0 {
            ask += &format!("{{\"command\":[\"get_property\",\"container-fps\"],\"request_id\":{ASK_FPS}}}\n");
        }
        round = round.wrapping_add(1);
        if wr.write_all(ask.as_bytes()).await.is_err() {
            return std::future::pending().await;
        }
        if let Some(cmd) = theme_cmd(&mut theme) {
            if wr.write_all(format!("{cmd}\n").as_bytes()).await.is_err() {
                return std::future::pending().await;
            }
        }
        while let Ok(cmd) = osd_rx.try_recv() {
            if wr.write_all(format!("{cmd}\n").as_bytes()).await.is_err() {
                return std::future::pending().await;
            }
        }
        let line = state::VIEW.lock().unwrap().stats.line();
        if line != last_stats {
            let cmd = format!(
                r#"{{"command":["set_property","user-data/gs/stats",{}]}}"#,
                serde_json::to_string(&line).unwrap_or_default()
            );
            if wr.write_all(format!("{cmd}
").as_bytes()).await.is_err() {
                return std::future::pending().await;
            }
            last_stats = line;
        }
        let c = state::VIEW_CTL.lock().unwrap().clone();
        let prev = synced.lock().unwrap().clone();
        if prev.as_ref() != Some(&c) {
            let mut cmds = Vec::new();
            if prev.as_ref().map(|p| p.volume) != Some(c.volume) {
                cmds.push(format!(r#"{{"command":["set_property","user-data/gs/volume",{}]}}"#, c.volume));
            }
            if prev.as_ref().map(|p| p.muted) != Some(c.muted) {
                cmds.push(format!(r#"{{"command":["set_property","user-data/gs/muted",{}]}}"#, c.muted));
            }
            if prev.as_ref().map(|p| p.on_top) != Some(c.on_top) {
                cmds.push(format!(r#"{{"command":["set_property","ontop",{}]}}"#, c.on_top));
            }
            if prev.as_ref().is_some_and(|p| p.fullscreen_toggles != c.fullscreen_toggles) {
                cmds.push(r#"{"command":["cycle","fullscreen"]}"#.into());
            }
            for cmd in cmds {
                if wr.write_all(format!("{cmd}\n").as_bytes()).await.is_err() {
                    return std::future::pending().await;
                }
            }
            *synced.lock().unwrap() = Some(c);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worst_second_of_the_minute() {
        let sec = |wait, host_pause, mbps| Second { fps: 60, wait, player: 1, host_pause, mbps, loss: 0.0 };
        let mut w = Worst::default();
        assert_eq!(w.text(), "");
        w.second(&sec(17, 0, 10.0), "10:00:01".into());
        w.second(&sec(300, 0, 26.5), "10:00:02".into());
        // O transmissor só avisou da pausa no segundo seguinte.
        w.second(&sec(18, 290, 9.0), "10:00:03".into());
        // Uma pausa menor, depois, não troca o pior momento nem a causa dele.
        w.second(&sec(90, 400, 9.0), "10:00:04".into());
        assert_eq!(w.wait, Some((300, "10:00:02".into(), 60, 290)));
        assert!(w.text().contains("300 ms sem vídeo às 10:00:02") && w.text().contains("pico 26.5"));
    }
}

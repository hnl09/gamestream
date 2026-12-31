//! Preferências do usuário (idioma, tema, nome e salas recentes), salvas em
//! %APPDATA%\GameStream\settings.json.

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        LazyLock, Mutex, Once,
    },
};

static EN: AtomicBool = AtomicBool::new(false);
static THEME: AtomicU8 = AtomicU8::new(0);
static INIT: Once = Once::new();

/// Sala em que o usuário já entrou (para reconectar com um clique).
#[derive(Clone, Debug, PartialEq)]
pub struct Recent {
    /// Código da sala (ex.: "KX792B", sem hífen).
    pub code: String,
    /// Nome do transmissor (ou o endereço, se ele não informou um nome).
    pub name: String,
    /// Última vez (segundos desde 1970).
    pub last: u64,
    /// Entrou na sua transmissão, mas você ainda não assistiu a ela.
    pub visitor: bool,
}

#[derive(Default)]
struct Extra {
    nick: String,
    recent: Vec<Recent>,
    /// Últimas escolhas da interface (fonte, áudio, qualidade...). Nunca inclui a senha.
    prefs: serde_json::Value,
    /// Espectadores já aprovados (hash da chave do espectador, nome): entram direto, sem sala de espera.
    trusted: Vec<(String, String)>,
    /// Sons de aviso desligados.
    mute_sounds: bool,
    /// Fechar a janela encerra o app (em vez de ficar na bandeja, perto do relógio).
    close_quits: bool,
    /// Replay instantâneo desligado (por padrão guarda os últimos 30 s enquanto transmite).
    no_replay: bool,
    /// Pasta escolhida para gravações e replays (vazio = Vídeos\GameStream).
    videos_dir: String,
    /// Não avisar quando alguém das salas recentes começar a transmitir.
    no_notify_live: bool,
    /// "Iniciar com o Windows" já foi ligado uma vez por padrão (depois vale a escolha do usuário).
    autostart_default: bool,
    /// Desenhar a janela com OpenGL (modo de compatibilidade) em vez de DirectX.
    opengl_ui: bool,
}

const MAX_TRUSTED: usize = 200;

static EXTRA: LazyLock<Mutex<Extra>> = LazyLock::new(|| Mutex::new(Extra::default()));
const MAX_RECENT: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    /// Padrão: grafite com laranja (original do GameStream).
    Grafite,
    Dracula,
    TokyoNight,
    Catppuccin,
    Gruvbox,
    Nord,
    RosePine,
    /// Claro (Catppuccin Latte).
    Latte,
}

impl Theme {
    pub const ALL: [Theme; 8] =
        [Theme::Grafite, Theme::Dracula, Theme::TokyoNight, Theme::Catppuccin, Theme::Gruvbox, Theme::Nord, Theme::RosePine, Theme::Latte];

    pub fn id(self) -> &'static str {
        match self {
            Theme::Grafite => "grafite",
            Theme::Dracula => "dracula",
            Theme::TokyoNight => "tokyo-night",
            Theme::Catppuccin => "catppuccin",
            Theme::Gruvbox => "gruvbox",
            Theme::Nord => "nord",
            Theme::RosePine => "rose-pine",
            Theme::Latte => "latte",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Theme::Grafite => "Grafite",
            Theme::Dracula => "Dracula",
            Theme::TokyoNight => "Tokyo Night",
            Theme::Catppuccin => "Catppuccin",
            Theme::Gruvbox => "Gruvbox",
            Theme::Nord => "Nord",
            Theme::RosePine => "Rosé Pine",
            Theme::Latte if is_en() => "Light (Latte)",
            Theme::Latte => "Claro (Latte)",
        }
    }

    /// Temas antigos (Padrão, Agente, Bioameaça) e desconhecidos viram o Grafite.
    fn from_id(s: &str) -> Theme {
        Theme::ALL.into_iter().find(|t| t.id() == s).unwrap_or(Theme::Grafite)
    }
}

fn path() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_else(|_| ".".into())).join("GameStream").join("settings.json")
}

/// Identidade de cada transmissor que você já assistiu (pins.rs).
pub fn known_hosts() -> PathBuf {
    path().with_file_name("known-hosts")
}

/// Português se o idioma do Windows OU o formato regional for português (muitos usuários no Brasil
/// usam o Windows em inglês com a região "Português (Brasil)"); caso contrário, inglês.
fn system_is_pt() -> bool {
    const LANG_PORTUGUESE: u16 = 0x16;
    let (ui, region) = unsafe {
        (windows::Win32::Globalization::GetUserDefaultUILanguage(), windows::Win32::Globalization::GetUserDefaultLangID())
    };
    (ui & 0x3ff) == LANG_PORTUGUESE || (region & 0x3ff) == LANG_PORTUGUESE
}

fn init() {
    INIT.call_once(|| {
        let saved: serde_json::Value = std::fs::read_to_string(path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        // Quem já usava o GameStream (versões anteriores eram só em português) continua em português;
        // instalações novas seguem o idioma/região do Windows.
        let existing_user = path().with_file_name("host-cert.der").exists();
        let en = match saved["lang"].as_str() {
            Some("en") => true,
            Some("pt") => false,
            _ => !(existing_user || system_is_pt()),
        };
        EN.store(en, Ordering::Relaxed);
        let theme = Theme::from_id(saved["theme"].as_str().unwrap_or("grafite"));
        THEME.store(Theme::ALL.iter().position(|t| *t == theme).unwrap_or(0) as u8, Ordering::Relaxed);
        let mut x = EXTRA.lock().unwrap();
        x.nick = crate::control::clean_name(saved["nick"].as_str().unwrap_or(""));
        x.prefs = saved["prefs"].clone();
        x.mute_sounds = saved["sounds"].as_bool() == Some(false);
        x.close_quits = saved["close_to_tray"].as_bool() == Some(false);
        x.no_replay = saved["replay"].as_bool() == Some(false);
        x.videos_dir = saved["videos_dir"].as_str().unwrap_or("").to_string();
        x.no_notify_live = saved["notify_live"].as_bool() == Some(false);
        x.autostart_default = saved["autostart_default"].as_bool() == Some(true);
        x.opengl_ui = saved["opengl_ui"].as_bool() == Some(true);
        x.trusted = saved["trusted"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| Some((t["k"].as_str()?.to_string(), t["name"].as_str().unwrap_or("").to_string())))
                    .take(MAX_TRUSTED)
                    .collect()
            })
            .unwrap_or_default();
        x.recent = saved["recent"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|r| {
                        Some(Recent {
                            code: r["code"].as_str()?.to_string(),
                            name: r["name"].as_str().unwrap_or("").to_string(),
                            last: r["last"].as_u64().unwrap_or(0),
                            visitor: r["visitor"].as_bool() == Some(true),
                        })
                    })
                    .take(MAX_RECENT)
                    .collect()
            })
            .unwrap_or_default();
    });
}

fn save() {
    let (notify_live, autostart_default, opengl_ui) = {
        let x = EXTRA.lock().unwrap();
        (!x.no_notify_live, x.autostart_default, x.opengl_ui)
    };
    let (nick, recent, prefs, trusted, sounds, to_tray, replay, videos_dir) = {
        let x = EXTRA.lock().unwrap();
        let trusted: Vec<serde_json::Value> = x.trusted.iter().map(|(k, n)| serde_json::json!({ "k": k, "name": n })).collect();
        let recent: Vec<serde_json::Value> = x
            .recent
            .iter()
            .map(|r| serde_json::json!({ "code": r.code, "name": r.name, "last": r.last, "visitor": r.visitor }))
            .collect();
        (x.nick.clone(), recent, x.prefs.clone(), trusted, !x.mute_sounds, !x.close_quits, !x.no_replay, x.videos_dir.clone())
    };
    let v = serde_json::json!({
        "lang": if is_en() { "en" } else { "pt" },
        "theme": theme().id(),
        "nick": nick,
        "recent": recent,
        "prefs": prefs,
        "trusted": trusted,
        "sounds": sounds,
        "close_to_tray": to_tray,
        "replay": replay,
        "videos_dir": videos_dir,
        "notify_live": notify_live,
        "autostart_default": autostart_default,
        "opengl_ui": opengl_ui,
    });
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, serde_json::to_string_pretty(&v).unwrap_or_default());
}

pub fn is_en() -> bool {
    init();
    EN.load(Ordering::Relaxed)
}

pub fn set_en(en: bool) {
    init();
    EN.store(en, Ordering::Relaxed);
    save();
}

pub fn theme() -> Theme {
    init();
    Theme::ALL[THEME.load(Ordering::Relaxed) as usize % Theme::ALL.len()]
}

pub fn set_theme(t: Theme) {
    init();
    THEME.store(Theme::ALL.iter().position(|x| *x == t).unwrap_or(0) as u8, Ordering::Relaxed);
    save();
}

/// Nome exibido no chat e para quem você transmite. Padrão: o nome do usuário do Windows.
pub fn nick() -> String {
    init();
    let n = EXTRA.lock().unwrap().nick.clone();
    if !n.is_empty() {
        return n;
    }
    let user = crate::control::clean_name(&std::env::var("USERNAME").unwrap_or_default());
    if user.is_empty() { crate::i18n::t("Jogador").to_string() } else { user }
}

/// Nome digitado pelo usuário (vazio = usar o padrão).
pub fn nick_raw() -> String {
    init();
    EXTRA.lock().unwrap().nick.clone()
}

pub fn set_nick(n: &str) {
    init();
    let n = crate::control::clean_name(n);
    {
        let mut x = EXTRA.lock().unwrap();
        if x.nick == n {
            return;
        }
        x.nick = n;
    }
    save();
}

/// Fechar a janela deixa o GameStream na bandeja (padrão: sim, como o Discord).
pub fn close_to_tray() -> bool {
    init();
    !EXTRA.lock().unwrap().close_quits
}

pub fn set_close_to_tray(on: bool) {
    init();
    EXTRA.lock().unwrap().close_quits = !on;
    save();
}

/// Replay instantâneo (guarda os últimos 30 s enquanto transmite; padrão: sim).
pub fn replay() -> bool {
    init();
    !EXTRA.lock().unwrap().no_replay
}

pub fn set_replay(on: bool) {
    init();
    EXTRA.lock().unwrap().no_replay = !on;
    save();
}

/// Pasta escolhida para gravações e replays (None = a padrão, Vídeos\GameStream).
pub fn videos_dir() -> Option<String> {
    init();
    Some(EXTRA.lock().unwrap().videos_dir.clone()).filter(|d| !d.is_empty())
}

pub fn set_videos_dir(dir: Option<String>) {
    init();
    EXTRA.lock().unwrap().videos_dir = dir.unwrap_or_default();
    save();
}

/// Iniciar com o Windows (na bandeja). Fica no registro do usuário, não no settings.json.
pub fn autostart() -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("reg")
        .args(["query", RUN_KEY, "/v", "GameStream"])
        .creation_flags(0x0800_0000)
        .output()
        .is_ok_and(|o| o.status.success())
}

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

pub fn set_autostart(on: bool) {
    use std::os::windows::process::CommandExt;
    let Ok(exe) = std::env::current_exe() else { return };
    let args: Vec<String> = if on {
        vec!["add".into(), RUN_KEY.into(), "/v".into(), "GameStream".into(), "/d".into(), format!("\"{}\" --tray", exe.display()), "/f".into()]
    } else {
        vec!["delete".into(), RUN_KEY.into(), "/v".into(), "GameStream".into(), "/f".into()]
    };
    let _ = std::process::Command::new("reg").args(args).creation_flags(0x0800_0000).output();
}

/// Cópia de teste/compilação (pasta temporária ou de build): não mexe no registro do Windows
/// (link gamestream:// e iniciar com o Windows), para não tomar o lugar do GameStream instalado.
pub fn throwaway_exe() -> bool {
    let exe = std::env::current_exe().map(|p| p.display().to_string().to_lowercase()).unwrap_or_default();
    let temp = std::env::var("TEMP").unwrap_or_default().to_lowercase();
    exe.is_empty() || (!temp.is_empty() && exe.starts_with(&temp)) || exe.contains(r"\target\") || exe.contains(r"-target\")
}

/// Liga "Iniciar com o Windows" (na bandeja) uma vez, na primeira abertura desta versão. Se o
/// usuário desligar depois, fica desligado. Cópias de teste/compilação (pasta temporária ou de
/// build) não se registram, para não tomar o lugar do GameStream instalado.
pub fn apply_autostart_default() {
    init();
    {
        let mut x = EXTRA.lock().unwrap();
        if x.autostart_default {
            return;
        }
        x.autostart_default = true;
    }
    save();
    if !throwaway_exe() && !autostart() {
        set_autostart(true);
    }
}

/// Modo de compatibilidade da janela (OpenGL em vez de DirectX). Vale ao abrir o app de novo.
pub fn opengl_ui() -> bool {
    init();
    EXTRA.lock().unwrap().opengl_ui
}

pub fn set_opengl_ui(on: bool) {
    init();
    EXTRA.lock().unwrap().opengl_ui = on;
    save();
}

/// Avisar (notificação do Windows) quando alguém das salas recentes começar a transmitir (padrão: sim).
pub fn notify_live() -> bool {
    init();
    !EXTRA.lock().unwrap().no_notify_live
}

pub fn set_notify_live(on: bool) {
    init();
    EXTRA.lock().unwrap().no_notify_live = !on;
    save();
}

/// Sons de aviso ligados (padrão: sim).
pub fn sounds() -> bool {
    init();
    !EXTRA.lock().unwrap().mute_sounds
}

pub fn set_sounds(on: bool) {
    init();
    EXTRA.lock().unwrap().mute_sounds = !on;
    save();
}

/// Espectador já aprovado antes (entra direto, sem sala de espera)?
pub fn is_trusted(hash: &str) -> bool {
    init();
    EXTRA.lock().unwrap().trusted.iter().any(|(k, _)| k == hash)
}

/// Lembra um espectador aprovado (atualiza o nome se já existir).
pub fn trust(hash: &str, name: &str) {
    init();
    {
        let mut x = EXTRA.lock().unwrap();
        if x.trusted.iter().any(|(k, n)| k == hash && n == name) {
            return;
        }
        x.trusted.retain(|(k, _)| k != hash);
        x.trusted.insert(0, (hash.to_string(), name.to_string()));
        x.trusted.truncate(MAX_TRUSTED);
    }
    save();
}

/// Esquece um espectador (ele volta a passar pela sala de espera).
pub fn untrust(hash: &str) {
    init();
    EXTRA.lock().unwrap().trusted.retain(|(k, _)| k != hash);
    save();
}

pub fn trusted_count() -> usize {
    init();
    EXTRA.lock().unwrap().trusted.len()
}

pub fn clear_trusted() {
    init();
    EXTRA.lock().unwrap().trusted.clear();
    save();
}

/// Últimas escolhas da interface (JSON livre; Null se nunca salvas).
pub fn prefs() -> serde_json::Value {
    init();
    EXTRA.lock().unwrap().prefs.clone()
}

pub fn set_prefs(v: serde_json::Value) {
    init();
    {
        let mut x = EXTRA.lock().unwrap();
        if x.prefs == v {
            return;
        }
        x.prefs = v;
    }
    save();
}

pub fn recent() -> Vec<Recent> {
    init();
    EXTRA.lock().unwrap().recent.clone()
}

/// Registra (ou atualiza) uma sala recente; a mais nova fica no topo.
pub fn add_recent(code: &str, name: &str) {
    init();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    {
        let mut x = EXTRA.lock().unwrap();
        let old_name = x.recent.iter().find(|r| r.code == code).map(|r| r.name.clone());
        x.recent.retain(|r| r.code != code);
        let name = if name.is_empty() { old_name.unwrap_or_default() } else { name.to_string() };
        x.recent.insert(0, Recent { code: code.to_string(), name, last: now, visitor: false });
        trim_recent(&mut x.recent);
    }
    save();
}

/// Lista cheia: sai primeiro quem só visitou você (há mais tempo), depois a sala mais antiga.
fn trim_recent(list: &mut Vec<Recent>) {
    while list.len() > MAX_RECENT {
        let oldest = list.iter().enumerate().filter(|(_, r)| r.visitor).min_by_key(|(_, r)| r.last).map(|(i, _)| i);
        list.remove(oldest.unwrap_or(list.len() - 1));
    }
}

/// Sala a que você assistiu por último (quem só visitou você não conta).
pub fn last_watched() -> Option<Recent> {
    recent().into_iter().find(|r| !r.visitor)
}

/// Alguém entrou na sua transmissão: vira amigo também. `true` = é novo na lista.
pub fn add_visitor(code: &str, name: &str, avatar: Option<&[u8]>) -> bool {
    init();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (new, visitor) = put_visitor(&mut EXTRA.lock().unwrap().recent, code, name, now);
    save();
    if let (true, Some(png)) = (visitor, avatar) {
        save_recent_avatar(code, png);
    }
    new
}

/// (é novo na lista, só visitou). O código vem do espectador, sem prova de que é dele: de quem você já
/// assistiu (identidade conferida na conexão), o nome e a foto não são trocados.
fn put_visitor(list: &mut Vec<Recent>, code: &str, name: &str, now: u64) -> (bool, bool) {
    if let Some(r) = list.iter_mut().find(|r| r.code == code) {
        r.last = now;
        if r.visitor && !name.is_empty() {
            r.name = name.to_string();
        }
        return (false, r.visitor);
    }
    list.insert(0, Recent { code: code.to_string(), name: name.to_string(), last: now, visitor: true });
    trim_recent(list);
    (list.iter().any(|r| r.code == code), true)
}

pub fn remove_recent(code: &str) {
    init();
    EXTRA.lock().unwrap().recent.retain(|r| r.code != code);
    save();
    let _ = std::fs::remove_file(recent_avatar_path(code));
}

fn recent_avatar_path(code: &str) -> PathBuf {
    let safe: String = code.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    path().with_file_name("recent").join(format!("{safe}.png"))
}

/// Guarda a foto do transmissor de uma sala recente (para mostrar na lista).
pub fn save_recent_avatar(code: &str, png: &[u8]) {
    let p = recent_avatar_path(code);
    if std::fs::read(&p).ok().as_deref() == Some(png) {
        return;
    }
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, png);
}

pub fn recent_avatar(code: &str) -> Option<std::sync::Arc<Vec<u8>>> {
    let png = std::fs::read(recent_avatar_path(code)).ok()?;
    crate::avatar::valid(&png).then(|| std::sync::Arc::new(png))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn friend(code: &str, last: u64, visitor: bool) -> Recent {
        Recent { code: code.into(), name: code.to_lowercase(), last, visitor }
    }

    #[test]
    fn quem_entra_na_transmissao_vira_amigo() {
        let mut l = vec![friend("AAA222", 5, false)];
        assert_eq!(put_visitor(&mut l, "BBB333", "isaa", 10), (true, true));
        assert_eq!(put_visitor(&mut l, "BBB333", "isa nova", 20), (false, true));
        assert_eq!((l.len(), l[0].name.as_str(), l[0].last), (2, "isa nova", 20));
        // De quem você já assistiu, um visitante não troca o nome.
        assert_eq!(put_visitor(&mut l, "AAA222", "impostor", 30), (false, false));
        assert_eq!((l[1].name.as_str(), l[1].last, l[1].visitor), ("aaa222", 30, false));
    }

    #[test]
    fn lista_cheia_tira_primeiro_os_visitantes() {
        let mut l: Vec<Recent> = (0..MAX_RECENT as u64).map(|i| friend(&format!("W{i}"), i, i == 3 || i == 7)).collect();
        assert!(put_visitor(&mut l, "NOVO22", "n", 99).0);
        assert_eq!(l.len(), MAX_RECENT);
        assert!(!l.iter().any(|r| r.code == "W3") && l.iter().any(|r| r.code == "W7"));
        // Só com quem você assistiu: visitante novo não tira ninguém.
        let mut l: Vec<Recent> = (0..MAX_RECENT as u64).map(|i| friend(&format!("W{i}"), i, false)).collect();
        assert_eq!(put_visitor(&mut l, "NOVO22", "n", 99), (false, true));
        assert!(l.len() == MAX_RECENT && l.iter().all(|r| !r.visitor));
    }
}

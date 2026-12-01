//! O que os amigos veem no aviso: "Fulano está jogando League of Legends" ou o título que a pessoa
//! escreveu ("Fulano está ao vivo: Ranked até o diamante").
//!
//! - Título preenchido na aba Transmitir: vale ele.
//! - Transmitindo uma janela: o nome do jogo dessa janela (pela descrição do .exe).
//! - Transmitindo o monitor: o jogo em primeiro plano nesse monitor, se parecer um jogo (janela
//!   ocupando o monitor inteiro, ou um jogo conhecido). Navegador, Discord, área de trabalho etc.
//!   nunca aparecem: aí o aviso fica só "está ao vivo".
//! - Modo privacidade: nada (só "está ao vivo").

use std::sync::Mutex;

use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::{CloseHandle, HWND, RECT},
        Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
        System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION},
        UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect, GetWindowTextW},
    },
};

pub const MAX_LEN: usize = 60;

#[derive(Clone, Debug, PartialEq)]
pub struct Activity {
    /// "game" ou "title".
    pub kind: String,
    pub text: String,
}

impl Activity {
    pub fn to_json(a: &Option<Activity>) -> serde_json::Value {
        match a {
            Some(a) => serde_json::json!({ "kind": a.kind, "text": a.text }),
            None => serde_json::Value::Null,
        }
    }

    pub fn from_json(v: &serde_json::Value) -> Option<Activity> {
        let kind = v["kind"].as_str().filter(|k| *k == "game" || *k == "title")?;
        let text = clean_text(v["text"].as_str()?);
        (!text.is_empty()).then(|| Activity { kind: kind.to_string(), text })
    }
}

static TITLE: Mutex<String> = Mutex::new(String::new());

fn clean_text(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    s.chars().take(MAX_LEN).collect()
}

/// Título da transmissão (opcional) escrito na aba Transmitir.
pub fn set_title(t: &str) {
    *TITLE.lock().unwrap() = clean_text(t);
}

/// Programas que nunca são "o jogo" (para não aparecer "jogando Google Chrome").
const NOT_GAMES: &[&str] = &[
    "explorer.exe", "chrome.exe", "msedge.exe", "firefox.exe", "opera.exe", "brave.exe", "vivaldi.exe", "discord.exe",
    "gamestream.exe", "mpv.exe", "obs64.exe", "obs32.exe", "spotify.exe", "whatsapp.exe", "telegram.exe", "teams.exe",
    "ms-teams.exe", "slack.exe", "code.exe", "notepad.exe", "notepad++.exe", "windowsterminal.exe", "cmd.exe",
    "powershell.exe", "pwsh.exe", "taskmgr.exe", "applicationframehost.exe", "vlc.exe", "steam.exe", "steamwebhelper.exe",
    "epicgameslauncher.exe", "battle.net.exe", "riotclientux.exe", "riot client.exe", "riotclientservices.exe",
    "searchhost.exe", "shellexperiencehost.exe", "startmenuexperiencehost.exe", "lockapp.exe", "textinputhost.exe",
    "winword.exe", "excel.exe", "powerpnt.exe", "outlook.exe", "olk.exe", "acrobat.exe", "claude.exe", "zoom.exe",
    "mspaint.exe", "photos.exe", "systemsettings.exe", "msedgewebview2.exe", "eadesktop.exe", "ubisoftconnect.exe",
    "upc.exe", "galaxyclient.exe", "xboxpcapp.exe",
];

/// Jogos conhecidos cujo nome do .exe/descrição não é bom.
fn known_game(exe: &str) -> Option<&'static str> {
    match exe {
        "leagueclientux.exe" | "league of legends.exe" => Some("League of Legends"),
        "valorant-win64-shipping.exe" => Some("VALORANT"),
        "cs2.exe" => Some("Counter-Strike 2"),
        "fortniteclient-win64-shipping.exe" => Some("Fortnite"),
        "r5apex.exe" | "r5apex_dx12.exe" => Some("Apex Legends"),
        "dota2.exe" => Some("Dota 2"),
        "javaw.exe" => Some("Minecraft"),
        _ => None,
    }
}

/// O que mostrar agora (None = só "está ao vivo"). Chamar com a transmissão ligada.
pub fn current() -> Option<Activity> {
    if crate::host::privacy() {
        return None;
    }
    let title = TITLE.lock().unwrap().clone();
    if !title.is_empty() {
        return Some(Activity { kind: "title".into(), text: title });
    }
    // Monitor inteiro: um Alt+Tab rápido para o Discord não tira o jogo do aviso (vale o último
    // jogo visto nos últimos 5 minutos).
    static LAST: Mutex<Option<(Activity, std::time::Instant)>> = Mutex::new(None);
    let now = detect_game();
    let mut last = LAST.lock().unwrap();
    match now {
        Some(a) => {
            *last = Some((a.clone(), std::time::Instant::now()));
            Some(a)
        }
        None => {
            let monitor = matches!(crate::host::live_source(), Some(crate::sources::Source::Monitor(_)));
            last.as_ref().filter(|(_, t)| monitor && t.elapsed() < std::time::Duration::from_secs(300)).map(|(a, _)| a.clone())
        }
    }
}

fn detect_game() -> Option<Activity> {
    let (hwnd, whole_monitor) = match crate::host::live_source()? {
        crate::sources::Source::Window { hwnd, .. } => (hwnd, None),
        crate::sources::Source::Monitor(i) => {
            let fg = unsafe { GetForegroundWindow() };
            (fg.0 as isize, Some(i))
        }
    };
    if hwnd == 0 || !crate::sources::window_alive(hwnd) {
        return None;
    }
    let pid = crate::sources::window_pid(hwnd)?;
    if pid == std::process::id() {
        return None;
    }
    let path = exe_path(pid)?;
    let exe = path.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase();
    if NOT_GAMES.contains(&exe.as_str()) {
        return None;
    }
    let known = known_game(&exe);
    if let Some(i) = whole_monitor {
        // Monitor inteiro: só conta uma janela que está nele e o ocupa todo (jogo em tela cheia
        // ou sem borda) — ou um jogo conhecido.
        let m = crate::sources::monitors().into_iter().find(|m| m.idx == i)?;
        let mut r = RECT::default();
        unsafe { GetWindowRect(HWND(hwnd as _), &mut r).ok()? };
        let covers = r.left <= m.x && r.top <= m.y && r.right >= m.x + m.w && r.bottom >= m.y + m.h;
        let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
        let on_it = cx >= m.x && cx < m.x + m.w && cy >= m.y && cy < m.y + m.h;
        if !on_it || !(covers || known.is_some()) || !crate::sources::is_plain_window(hwnd) {
            return None;
        }
    }
    let name = match known {
        Some(k) => k.to_string(),
        None => file_description(&path).map(|d| clean_game_name(&d)).filter(|d| !d.is_empty()).unwrap_or_else(|| {
            let mut buf = [0u16; 256];
            let n = unsafe { GetWindowTextW(HWND(hwnd as _), &mut buf) } as usize;
            clean_game_name(&String::from_utf16_lossy(&buf[..n]))
        }),
    };
    let text = clean_text(&name);
    (!text.is_empty()).then(|| Activity { kind: "game".into(), text })
}

/// "League of Legends (TM) Client" -> "League of Legends"; "Game-Win64-Shipping" -> "Game".
pub fn clean_game_name(s: &str) -> String {
    let mut t = s.to_string();
    for junk in ["(TM)", "(tm)", "™", "®", "(R)", "(C)", "©"] {
        t = t.replace(junk, "");
    }
    let mut t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    loop {
        let lower = t.to_ascii_lowercase();
        let cut = [" client", " launcher", "-win64-shipping", " (64-bit)", " x64", " - ", ".exe"]
            .iter()
            .find_map(|suf| if *suf == " - " { lower.find(suf) } else { lower.ends_with(suf).then(|| t.len() - suf.len()) });
        match cut {
            Some(i) if i > 0 => t.truncate(i),
            _ => break,
        }
        t = t.trim().to_string();
    }
    t.trim().to_string()
}

/// Nome do .exe (minúsculo) dono da janela, ex.: "pioneergame.exe".
pub fn exe_of_window(hwnd: isize) -> Option<String> {
    let path = exe_path(crate::sources::window_pid(hwnd)?)?;
    Some(path.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase()).filter(|e| !e.is_empty())
}

fn exe_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// "Descrição do arquivo" do .exe (ex.: "Counter-Strike 2").
fn file_description(path: &str) -> Option<String> {
    let wpath: Vec<u16> = path.encode_utf16().chain([0]).collect();
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(wpath.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(wpath.as_ptr()), 0, size, data.as_mut_ptr() as _).ok()?;
        // Idioma/código de página da primeira tradução.
        let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut n = 0u32;
        let sub: Vec<u16> = "\\VarFileInfo\\Translation".encode_utf16().chain([0]).collect();
        let langs = if VerQueryValueW(data.as_ptr() as _, PCWSTR(sub.as_ptr()), &mut p, &mut n).as_bool() && n >= 4 {
            let w = std::slice::from_raw_parts(p as *const u16, 2);
            vec![format!("{:04x}{:04x}", w[0], w[1]), "040904b0".into(), "040904e4".into()]
        } else {
            vec!["040904b0".into(), "040904e4".into()]
        };
        for field in ["FileDescription", "ProductName"] {
            for l in &langs {
                let q: Vec<u16> = format!("\\StringFileInfo\\{l}\\{field}").encode_utf16().chain([0]).collect();
                let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
                let mut n = 0u32;
                if VerQueryValueW(data.as_ptr() as _, PCWSTR(q.as_ptr()), &mut p, &mut n).as_bool() && n > 1 {
                    let s = String::from_utf16_lossy(std::slice::from_raw_parts(p as *const u16, n as usize));
                    let s = s.trim_end_matches('\0').trim().to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nomes_de_jogo() {
        assert_eq!(clean_game_name("League of Legends (TM) Client"), "League of Legends");
        assert_eq!(clean_game_name("Counter-Strike 2"), "Counter-Strike 2");
        assert_eq!(clean_game_name("Hades II - Steam"), "Hades II");
        assert_eq!(clean_game_name("ShooterGame-Win64-Shipping"), "ShooterGame");
        assert_eq!(clean_game_name("Elden Ring™"), "Elden Ring");
    }

    #[test]
    fn json_ida_e_volta() {
        let a = Some(Activity { kind: "game".into(), text: "Dota 2".into() });
        assert_eq!(Activity::from_json(&Activity::to_json(&a)), a);
        assert_eq!(Activity::from_json(&serde_json::json!({ "kind": "x", "text": "y" })), None);
        assert_eq!(Activity::from_json(&serde_json::Value::Null), None);
    }
}

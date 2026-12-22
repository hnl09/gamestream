//! Fontes de captura: monitores (saídas DXGI, mesma numeração do ddagrab) e janelas.
//! Janela = recorte da área da janela no monitor onde ela está (continua zero-copy na GPU).

use std::ffi::c_void;

use anyhow::{bail, Context, Result};
use windows::Win32::{
    Foundation::{BOOL, HWND, LPARAM, POINT, RECT, TRUE},
    Graphics::{
        Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
        Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
        Gdi::ClientToScreen,
    },
    UI::WindowsAndMessaging::{
        EnumWindows, GetClientRect, GetWindow, GetWindowLongW, GetWindowTextW, IsIconic, IsWindow, IsWindowVisible,
        GWL_EXSTYLE, GW_OWNER, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    },
};

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Monitor(u32),
    Window { hwnd: isize, title: String },
}

#[derive(Clone, Debug)]
pub struct MonitorInfo {
    pub idx: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// HMONITOR do monitor (para a captura pelo Windows Graphics Capture).
    pub hmon: isize,
}

impl MonitorInfo {
    pub fn label(&self) -> String {
        let primary = if self.x == 0 && self.y == 0 { crate::i18n::t(" (principal)") } else { "" };
        format!("Monitor {} — {}x{}{}", self.idx + 1, self.w, self.h, primary)
    }
}

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    /// Minimizada agora (aparece na lista, mas precisa ser restaurada para transmitir).
    pub minimized: bool,
    /// Explicação curta para a lista (ex.: "cliente do LoL"); vazia se não houver.
    pub note: String,
}

/// Janelas conhecidas que confundem (o jogo do LoL se chama "... (TM) Client").
fn known_note(exe: &str) -> &'static str {
    match exe.to_ascii_lowercase().as_str() {
        "leagueclientux.exe" => crate::i18n::t("cliente do LoL"),
        "league of legends.exe" => crate::i18n::t("partida do LoL: só existe durante o jogo"),
        "riotclientux.exe" | "riot client.exe" => "Riot Client",
        "valorant-win64-shipping.exe" => crate::i18n::t("partida do Valorant"),
        _ => "",
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Capture {
    pub output_idx: u32,
    /// (offset_x, offset_y, largura, altura) dentro do monitor.
    pub crop: Option<(i32, i32, i32, i32)>,
    /// Captura nativa da janela (Windows Graphics Capture): segue a janela e funciona mesmo coberta.
    pub hwnd: Option<isize>,
    /// Monitor inteiro pelo Windows Graphics Capture (HMONITOR) em vez do Desktop Duplication (ddagrab).
    /// Usado como alternativa quando o ddagrab falha seguidamente (alguns jogos em tela cheia exclusiva).
    pub hmonitor: Option<isize>,
}

/// HMONITOR da saída `idx` (mesma numeração do ddagrab).
pub fn hmonitor_for(idx: u32) -> Option<isize> {
    monitors().into_iter().find(|m| m.idx == idx).map(|m| m.hmon).filter(|h| *h != 0)
}

/// Tamanho da área interna da janela.
pub fn client_size(hwnd: isize) -> Option<(i32, i32)> {
    let mut r = RECT::default();
    unsafe { GetClientRect(HWND(hwnd as *mut c_void), &mut r).ok()? };
    Some((r.right - r.left, r.bottom - r.top))
}

/// A janela ainda existe.
pub fn window_alive(hwnd: isize) -> bool {
    unsafe { IsWindow(HWND(hwnd as *mut c_void)).as_bool() }
}

/// Existe, está visível e não está minimizada (dá para capturar).
pub fn window_shown(hwnd: isize) -> bool {
    let h = HWND(hwnd as *mut c_void);
    unsafe { IsWindow(h).as_bool() && IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() }
}

/// Janela "normal" de aplicativo: sem dono (não é popup/diálogo) e não é overlay (transparente,
/// em camadas ou que não recebe foco).
pub fn is_plain_window(hwnd: isize) -> bool {
    let h = HWND(hwnd as *mut c_void);
    unsafe {
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        let overlay = WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0;
        ex & overlay == 0 && GetWindow(h, GW_OWNER).map_or(true, |o| o.0.is_null())
    }
}

/// Processo dono da janela (para capturar só o som dele).
pub fn window_pid(hwnd: isize) -> Option<u32> {
    let mut pid = 0u32;
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(HWND(hwnd as *mut c_void), Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

/// Monitores do adaptador principal, na mesma ordem que o ddagrab (`output_idx`).
pub fn monitors() -> Vec<MonitorInfo> {
    let mut out = Vec::new();
    unsafe {
        let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        let Ok(ad) = f.EnumAdapters1(0) else { return out };
        let mut i = 0;
        while let Ok(o) = ad.EnumOutputs(i) {
            if let Ok(d) = o.GetDesc() {
                let r = d.DesktopCoordinates;
                let name = String::from_utf16_lossy(&d.DeviceName).trim_end_matches('\0').to_string();
                out.push(MonitorInfo {
                    idx: i,
                    name,
                    x: r.left,
                    y: r.top,
                    w: r.right - r.left,
                    h: r.bottom - r.top,
                    hmon: d.Monitor.0 as isize,
                });
            }
            i += 1;
        }
    }
    out
}

/// Foto reduzida do monitor (RGBA, até `max_w` de largura) para a miniatura da tela Transmitir.
pub fn monitor_thumb(m: &MonitorInfo, max_w: i32) -> Option<([usize; 2], Vec<u8>)> {
    use windows::Win32::Graphics::Gdi::*;
    if m.w <= 0 || m.h <= 0 {
        return None;
    }
    let w = max_w.min(m.w);
    let h = (m.h as i64 * w as i64 / m.w as i64).max(1) as i32;
    let mut px = vec![0u8; (w * h * 4) as usize];
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        SetStretchBltMode(mem, HALFTONE);
        let ok = StretchBlt(mem, 0, 0, w, h, screen, m.x, m.y, m.w, m.h, SRCCOPY).as_bool();
        SelectObject(mem, old);
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // de cima para baixo
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let lines = GetDIBits(mem, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut c_void), &mut bi, DIB_RGB_COLORS);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        if !ok || lines != h {
            return None;
        }
    }
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2);
        p[3] = 255;
    }
    Some(([w as usize, h as usize], px))
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    let v = &mut *(lp.0 as *mut Vec<WindowInfo>);
    if !IsWindowVisible(hwnd).as_bool() {
        return TRUE;
    }
    let minimized = IsIconic(hwnd).as_bool();
    if (GetWindowLongW(hwnd, GWL_EXSTYLE) as u32) & WS_EX_TOOLWINDOW.0 != 0 {
        return TRUE;
    }
    let mut cloaked = 0u32;
    let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4);
    if cloaked != 0 {
        return TRUE;
    }
    let mut buf = [0u16; 256];
    let n = GetWindowTextW(hwnd, &mut buf);
    if n <= 0 {
        return TRUE;
    }
    let mut r = RECT::default();
    // Minimizada tem área 0: entra na lista mesmo assim (é restaurada ao começar a transmitir).
    if !minimized && (GetClientRect(hwnd, &mut r).is_err() || r.right - r.left < 200 || r.bottom - r.top < 150) {
        return TRUE;
    }
    let title = String::from_utf16_lossy(&buf[..n as usize]);
    // O próprio GameStream (janela, pré-visualização, câmeras): transmitir isso faria efeito espelho.
    if title == "GameStream" || title == "Program Manager" || title.starts_with("GameStream - ") || title.starts_with("📷 ") {
        return TRUE;
    }
    v.push(WindowInfo { hwnd: hwnd.0 as isize, title, minimized, note: String::new() });
    TRUE
}

fn enum_all() -> Vec<WindowInfo> {
    let mut v: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut v as *mut Vec<WindowInfo> as isize));
    }
    v
}

/// Janelas visíveis e não minimizadas (jogos, apps) que podem ser capturadas agora.
pub fn windows() -> Vec<WindowInfo> {
    enum_all().into_iter().filter(|w| !w.minimized).collect()
}

/// Janelas para a lista da interface: inclui as minimizadas e explica as que confundem.
pub fn windows_for_picker() -> Vec<WindowInfo> {
    let procs = crate::procaudio::processes();
    let exe: std::collections::HashMap<u32, String> = procs.into_iter().map(|p| (p.pid, p.exe)).collect();
    enum_all()
        .into_iter()
        .map(|mut w| {
            let mut notes: Vec<&str> = Vec::new();
            if let Some(e) = window_pid(w.hwnd).and_then(|p| exe.get(&p)) {
                let k = known_note(e);
                if !k.is_empty() {
                    notes.push(k);
                }
            }
            if w.minimized {
                notes.push(crate::i18n::t("minimizada"));
            }
            w.note = notes.join(" · ");
            w
        })
        .collect()
}

/// Restaura uma janela minimizada sem roubar o foco (para poder transmiti-la).
pub fn restore_no_activate(hwnd: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWNOACTIVATE};
    unsafe {
        let _ = ShowWindow(HWND(hwnd as *mut c_void), SW_SHOWNOACTIVATE);
    }
}

pub fn resolve(src: &Source) -> Result<Capture> {
    match src {
        Source::Monitor(i) => Ok(Capture { output_idx: *i, crop: None, hwnd: None, hmonitor: None }),
        Source::Window { hwnd, title } => unsafe {
            let h = HWND(*hwnd as *mut c_void);
            if !IsWindow(h).as_bool() {
                bail!("{}", crate::tr!("a janela \"{title}\" não existe mais", "the window \"{title}\" no longer exists"));
            }
            if IsIconic(h).as_bool() {
                bail!("{}", crate::tr!("a janela \"{title}\" está minimizada", "the window \"{title}\" is minimized"));
            }
            let mut r = RECT::default();
            GetClientRect(h, &mut r)?;
            let mut p = POINT { x: 0, y: 0 };
            let _ = ClientToScreen(h, &mut p);
            let (w, hh) = (r.right - r.left, r.bottom - r.top);
            let (cx, cy) = (p.x + w / 2, p.y + hh / 2);
            let mons = monitors();
            let m = mons
                .iter()
                .find(|m| cx >= m.x && cx < m.x + m.w && cy >= m.y && cy < m.y + m.h)
                .context(crate::i18n::t("a janela não está em um monitor do adaptador de vídeo principal"))?;
            let ox = (p.x - m.x).max(0);
            let oy = (p.y - m.y).max(0);
            let cw = w.min(m.w - ox) & !1; // HEVC precisa de dimensões pares
            let ch = hh.min(m.h - oy) & !1;
            if cw < 64 || ch < 64 {
                bail!("{}", crate::tr!("a janela \"{title}\" é pequena demais", "the window \"{title}\" is too small"));
            }
            Ok(Capture { output_idx: m.idx, crop: Some((ox, oy, cw, ch)), hwnd: None, hmonitor: None })
        },
    }
}

/// Acha uma janela pelo título (parte do nome, sem diferenciar maiúsculas). Usado na linha de comando.
pub fn find_window(part: &str) -> Option<WindowInfo> {
    let p = part.to_lowercase();
    windows().into_iter().find(|w| w.title.to_lowercase().contains(&p))
}

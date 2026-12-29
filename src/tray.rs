//! Ícone na bandeja do Windows (perto do relógio) e atalhos globais de quem transmite.
//!
//! Fechar a janela deixa o GameStream na bandeja (como o Discord): ele continua transmitindo ou
//! assistindo, e as "Salas recentes" continuam sendo acompanhadas. Clique no ícone: abre a janela.
//! Botão direito: menu (Abrir / Sair). Enquanto transmite, os atalhos globais ficam ativos:
//!   Ctrl+F9  = modo privacidade (os espectadores veem "Volto já"),
//!   Ctrl+F10 = salvar o replay (os últimos 30 s).

use std::sync::{
    atomic::{AtomicBool, AtomicIsize, Ordering},
    OnceLock,
};

use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_CONTROL, MOD_NOREPEAT, VK_F10, VK_F9},
            Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW},
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, EnumWindows, GetCursorPos,
                GetMessageW, GetSystemMetrics, GetWindowTextW, GetWindowThreadProcessId, IsIconic, LoadIconW, LoadImageW, PostMessageW,
                RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer, ShowWindow, TrackPopupMenu, TranslateMessage,
                HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, SM_CYSMICON,
                SW_HIDE, SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_APP, WM_CLOSE,
                WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPED,
            },
        },
    },
};

const WM_TRAY: u32 = WM_APP + 1;
const HK_PRIVACY: i32 = 1;
const HK_REPLAY: i32 = 2;
const CMD_OPEN: usize = 10;
const CMD_QUIT: usize = 11;

static CTX: OnceLock<eframe::egui::Context> = OnceLock::new();
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
/// O usuário pediu para sair pelo menu da bandeja: a interface encerra tudo e fecha.
pub static QUIT: AtomicBool = AtomicBool::new(false);
/// Atalhos registrados (só enquanto transmite).
static HOTKEY_PRIVACY: AtomicBool = AtomicBool::new(false);
static HOTKEY_REPLAY: AtomicBool = AtomicBool::new(false);

/// Cria o ícone da bandeja (uma vez). `ctx` acorda a interface quando algo acontece.
pub fn start(ctx: eframe::egui::Context) {
    if CTX.set(ctx).is_err() {
        return;
    }
    std::thread::Builder::new().name("tray".into()).spawn(run).ok();
}

/// A janela principal do GameStream (deste processo).
fn main_window() -> Option<HWND> {
    struct Find {
        pid: u32,
        found: Option<isize>,
    }
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        let f = &mut *(l.0 as *mut Find);
        let mut p = 0u32;
        GetWindowThreadProcessId(h, Some(&mut p));
        if p == f.pid {
            let mut buf = [0u16; 32];
            let n = GetWindowTextW(h, &mut buf) as usize;
            if String::from_utf16_lossy(&buf[..n]) == "GameStream" {
                f.found = Some(h.0 as isize);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
    let mut f = Find { pid: std::process::id(), found: None };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut f as *mut Find as isize));
    }
    f.found.map(|h| HWND(h as _))
}

/// A janela está "na bandeja": fora da tela e sem botão na barra de tarefas.
///
/// Não usamos SW_HIDE: com a janela escondida o Windows nunca a redesenha, e o eframe fica
/// esperando esse redesenho em modo "conferir sem parar" — 100% de um núcleo do processador.
/// Fora da tela ela continua sendo redesenhada normalmente (e bem devagar, ver `is_hidden`).
static HIDDEN: AtomicBool = AtomicBool::new(false);
static SAVED_RECT: std::sync::Mutex<Option<(i32, i32, i32, i32)>> = std::sync::Mutex::new(None);
const PARK: i32 = -32000 + 200; // longe de qualquer monitor (mas não na posição de "minimizada")

pub fn is_hidden() -> bool {
    HIDDEN.load(Ordering::Relaxed)
}

fn set_toolwindow(h: HWND, on: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW};
    unsafe {
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let ex = if on { (ex | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0 } else { (ex & !WS_EX_TOOLWINDOW.0) | WS_EX_APPWINDOW.0 };
        SetWindowLongPtrW(h, GWL_EXSTYLE, ex as isize);
    }
}

/// Mostra (e traz para a frente) a janela principal.
pub fn show_main() {
    if let Some(h) = main_window() {
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER};
            if HIDDEN.swap(false, Ordering::Relaxed) {
                // Volta para onde estava e com botão na barra de tarefas (o estilo só vale
                // na barra depois de esconder e mostrar de novo).
                let _ = ShowWindow(h, SW_HIDE);
                set_toolwindow(h, false);
                if let Some((x, y, w, hh)) = SAVED_RECT.lock().unwrap().take() {
                    let _ = SetWindowPos(h, None, x, y, w, hh, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
            let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
            // Ficou fora da tela mesmo assim (posição perdida): traz para o canto do monitor principal.
            let mut r = windows::Win32::Foundation::RECT::default();
            if GetWindowRect(h, &mut r).is_ok() && r.left <= PARK + 1000 {
                crate::logfile::write("[interface] a janela estava fora da tela; trazida de volta.");
                let _ = SetWindowPos(h, None, 80, 80, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            let _ = SetForegroundWindow(h);
        }
        // De volta à barra de tarefas: garante o ícone (e o fundo) de novo.
        polish_main_window(None);
    }
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

/// "Esconde" a janela principal (o app continua na bandeja): tira da tela e da barra de tarefas.
pub fn hide_main() {
    if let Some(h) = main_window() {
        unsafe {
            use windows::Win32::Foundation::RECT;
            use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNOACTIVATE};
            if HIDDEN.swap(true, Ordering::Relaxed) {
                return;
            }
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            let mut r = RECT::default();
            if GetWindowRect(h, &mut r).is_ok() {
                *SAVED_RECT.lock().unwrap() = Some((r.left, r.top, r.right - r.left, r.bottom - r.top));
            }
            let _ = ShowWindow(h, SW_HIDE);
            set_toolwindow(h, true);
            let _ = SetWindowPos(h, None, PARK, PARK, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        }
    }
}

/// Cor de fundo do tema (0xRRGGBB) para o que o Windows mostra antes do primeiro desenho.
static WINDOW_BG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x121316);

/// Acerta a "aparência de sistema" da janela principal: o ícone grande e o pequeno do .exe (a
/// barra de tarefas usa o grande; sem ele o botão e a miniatura ficavam em branco) e um fundo
/// escuro da cor do tema (sem ele, qualquer instante antes do desenho aparece branco).
/// `bg` = cor de fundo do tema, ou None para manter a última.
pub fn polish_main_window(bg: Option<(u8, u8, u8)>) {
    use windows::Win32::Graphics::Gdi::CreateSolidBrush;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetClassLongPtrW, GCLP_HBRBACKGROUND, GCLP_HICON, GCLP_HICONSM, SM_CXICON, SM_CYICON, WM_SETICON,
    };
    if let Some((r, g, b)) = bg {
        WINDOW_BG.store((r as u32) << 16 | (g as u32) << 8 | b as u32, Ordering::Relaxed);
    }
    let Some(h) = main_window() else { return };
    unsafe {
        // Carregados uma vez só (os mesmos ícones servem para sempre).
        static ICONS: OnceLock<(isize, isize)> = OnceLock::new();
        let (big, small) = *ICONS.get_or_init(|| {
            let inst = GetModuleHandleW(None).unwrap_or_default();
            let load = |w: i32, hh: i32| {
                LoadImageW(inst, PCWSTR(1 as *const u16), IMAGE_ICON, w, hh, LR_DEFAULTCOLOR).map(|i| i.0 as isize).unwrap_or(0)
            };
            (load(GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON)), load(GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)))
        });
        if big != 0 {
            let _ = PostMessageW(h, WM_SETICON, WPARAM(1), LPARAM(big));
            SetClassLongPtrW(h, GCLP_HICON, big);
        }
        if small != 0 {
            let _ = PostMessageW(h, WM_SETICON, WPARAM(0), LPARAM(small));
            SetClassLongPtrW(h, GCLP_HICONSM, small);
        }
        // Um pincel por cor (troca de tema cria outro; os antigos são poucos).
        let c = WINDOW_BG.load(Ordering::Relaxed);
        static LAST_BRUSH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
        if LAST_BRUSH.swap(c as u64, Ordering::Relaxed) == c as u64 {
            return;
        }
        let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF((c >> 16) & 0xff | (c & 0xff00) | (c & 0xff) << 16));
        SetClassLongPtrW(h, GCLP_HBRBACKGROUND, brush.0 as isize);
    }
}

/// Último quadro desenhado pela interface (ms desde que o app abriu).
static LAST_FRAME_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static T0: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);
static LAST_KICK_LOG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_ms() -> u64 {
    T0.elapsed().as_millis() as u64
}

/// A interface desenhou um quadro (chamado a cada atualização da tela).
pub fn frame_tick() {
    LAST_FRAME_MS.store(now_ms().max(1), Ordering::Relaxed);
}

/// Vigia da tela: o eframe pede ao Windows para redesenhar e espera a mensagem de "pintar". Se ela
/// não chega (acontece quando um jogo em tela cheia fecha por cima da janela), a interface para de
/// se atualizar para sempre: a imagem fica parada e os cliques não aparecem. Aqui, se a janela está
/// visível e não desenha nada há um tempo, forçamos o redesenho.
fn kick_if_stalled() {
    use windows::Win32::Graphics::Gdi::InvalidateRect;
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    let last = LAST_FRAME_MS.load(Ordering::Relaxed);
    if last == 0 {
        return; // ainda abrindo
    }
    // Na bandeja ela redesenha a cada 2 s; aberta, a cada 0,25 s.
    let limit = if is_hidden() { 6000 } else { 1500 };
    let now = now_ms();
    if now.saturating_sub(last) < limit {
        return;
    }
    let Some(h) = main_window() else { return };
    unsafe {
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return; // minimizada: não precisa desenhar
        }
        let _ = InvalidateRect(h, None, false);
    }
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
    // Registra (no máximo uma vez por minuto) para dar para ver se aconteceu.
    if now.saturating_sub(LAST_KICK_LOG.load(Ordering::Relaxed)) > 60_000 {
        LAST_KICK_LOG.store(now, Ordering::Relaxed);
        crate::logfile::write(&format!("[interface] a tela parou de se atualizar há {:.1} s; redesenho forçado.", now.saturating_sub(last) as f64 / 1000.0));
    }
}

/// Até quando redesenhar a cada segundo depois de uma mudança de modo da tela.
static FORCE_UNTIL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Pede ao Windows para redesenhar a janela inteira (com a moldura) e acorda a interface.
fn force_redraw() {
    use windows::Win32::Graphics::Gdi::{RedrawWindow, RDW_ALLCHILDREN, RDW_FRAME, RDW_INVALIDATE};
    if let Some(h) = main_window() {
        unsafe {
            let _ = RedrawWindow(h, None, None, RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN);
        }
    }
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

/// O ícone da bandeja existe (a janela pode ser escondida sem "sumir" o app).
pub fn active() -> bool {
    TRAY_HWND.load(Ordering::Relaxed) != 0
}

fn wide(s: &str, out: &mut [u16]) {
    let v: Vec<u16> = s.encode_utf16().take(out.len() - 1).collect();
    out[..v.len()].copy_from_slice(&v);
    out[v.len()] = 0;
}

/// Ícone pequeno da bandeja, carregado uma vez só. Ele é usado a cada segundo: carregar de novo a cada
/// vez gastava, em menos de uma hora, os 10.000 objetos gráficos que o Windows dá a cada programa, e
/// aí a janela e os avisos ficavam invisíveis e o ícone virava o genérico. Não destruir.
fn icon() -> HICON {
    static ICON: OnceLock<isize> = OnceLock::new();
    let h = *ICON.get_or_init(|| unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let (cx, cy) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        match LoadImageW(inst, PCWSTR(1 as *const u16), IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR) {
            Ok(h) => h.0 as isize,
            Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default().0 as isize,
        }
    });
    HICON(h as _)
}

fn notify_data(hwnd: HWND, tip: &str) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon(),
        ..Default::default()
    };
    wide(tip, &mut nid.szTip);
    nid
}

/// Texto ao passar o mouse no ícone: o que o GameStream está fazendo agora.
fn tooltip() -> String {
    let (hosting, viewers, privacy, rec) = crate::state::host(|h| (h.invite.is_some(), h.viewers.len(), h.privacy, h.recording.is_some()));
    let watching = crate::state::view(|v| v.phase == crate::state::ViewPhase::Connected);
    let mut s = String::from("GameStream");
    if hosting {
        s += &crate::tr!(" — transmitindo ({viewers} assistindo)", " — streaming ({viewers} watching)");
        if privacy {
            s += crate::i18n::t(" · privacidade");
        }
        if rec {
            s += crate::i18n::t(" · gravando");
        }
    } else if watching {
        s += crate::i18n::t(" — assistindo");
    }
    s
}

/// Ícone `size`×`size`: a foto (PNG) ou o ícone do app. Quem pede destrói (DestroyIcon).
pub fn big_icon(png: Option<&[u8]>, size: i32) -> HICON {
    use windows::Win32::UI::WindowsAndMessaging::CreateIconFromResourceEx;
    unsafe {
        let (cx, cy) = (size, size);
        if let Some(png) = png {
            if let Ok(h) = CreateIconFromResourceEx(png, true, 0x0003_0000, cx, cy, LR_DEFAULTCOLOR) {
                return h;
            }
        }
        let inst = GetModuleHandleW(None).unwrap_or_default();
        match LoadImageW(inst, PCWSTR(1 as *const u16), IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR) {
            Ok(h) => HICON(h.0),
            // Do sistema (compartilhado): o DestroyIcon de quem pediu não o afeta.
            Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        }
    }
}

/// Pedido de aviso próprio (src/popup.rs), entregue à thread da bandeja.
struct PopupReq {
    title: String,
    body: String,
    code: String,
    png: Option<Vec<u8>>,
}
static POPUP_REQ: std::sync::Mutex<Option<PopupReq>> = std::sync::Mutex::new(None);
const WM_POPUP: u32 = WM_APP + 2;

/// Mostra o aviso próprio do GameStream (janelinha no canto). Pode ser chamado de qualquer thread.
pub fn popup(title: &str, body: &str, code: &str, png: Option<&[u8]>) {
    let h = TRAY_HWND.load(Ordering::Relaxed);
    if h == 0 {
        return;
    }
    *POPUP_REQ.lock().unwrap() =
        Some(PopupReq { title: title.to_string(), body: body.to_string(), code: code.to_string(), png: png.map(|p| p.to_vec()) });
    unsafe {
        let _ = PostMessageW(HWND(h as _), WM_POPUP, WPARAM(0), LPARAM(0));
    }
}

fn add_icon(hwnd: HWND) {
    let nid = notify_data(hwnd, &tooltip());
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

/// Registra os atalhos só enquanto servem para algo (não "rouba" Ctrl+F9/F10 dos outros programas à
/// toa): Ctrl+F9 transmitindo; Ctrl+F10 transmitindo (replay) ou assistindo (clipe).
fn sync_hotkeys(hwnd: HWND) {
    let hosting = crate::state::host(|h| h.invite.is_some());
    set_hotkey(hwnd, HK_PRIVACY, VK_F9.0 as u32, &HOTKEY_PRIVACY, hosting, || {
        crate::i18n::t("[atalho] Ctrl+F9 já é usado por outro programa; use o botão do modo privacidade.")
    });
    set_hotkey(hwnd, HK_REPLAY, VK_F10.0 as u32, &HOTKEY_REPLAY, hosting || crate::clip::active(), || {
        crate::i18n::t("[atalho] Ctrl+F10 já é usado por outro programa; use o botão de salvar replay.")
    });
}

fn set_hotkey(hwnd: HWND, id: i32, vk: u32, on: &AtomicBool, want: bool, taken: impl Fn() -> &'static str) {
    if want == on.swap(want, Ordering::Relaxed) {
        return;
    }
    unsafe {
        if !want {
            let _ = UnregisterHotKey(hwnd, id);
        } else if RegisterHotKey(hwnd, id, MOD_CONTROL | MOD_NOREPEAT, vk).is_err() {
            crate::state::log(taken());
        }
    }
}

/// Ctrl+F10: replay da sua transmissão e/ou clipe da que você está assistindo.
fn replay_pressed() {
    let clip = crate::clip::active();
    if crate::state::host(|h| h.invite.is_some()) || !clip {
        crate::host::save_replay();
    }
    if clip {
        crate::clip::save();
    }
}

fn menu(hwnd: HWND) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let open: Vec<u16> = crate::i18n::t("Abrir GameStream").encode_utf16().chain([0]).collect();
        let quit_s: Vec<u16> = crate::i18n::t("Sair").encode_utf16().chain([0]).collect();
        let _ = AppendMenuW(m, MF_STRING, CMD_OPEN, PCWSTR(open.as_ptr()));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(m, MF_STRING, CMD_QUIT, PCWSTR(quit_s.as_ptr()));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Necessário para o menu fechar ao clicar fora dele.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, None);
        let _ = DestroyMenu(m);
        match cmd.0 as usize {
            CMD_OPEN => show_main(),
            CMD_QUIT => quit(),
            _ => {}
        }
    }
}

/// Sair de verdade: a interface encerra a transmissão/sessão e fecha.
fn quit() {
    QUIT.store(true, Ordering::Relaxed);
    // A interface só processa quadros com a janela visível.
    show_main();
    if let Some(h) = main_window() {
        unsafe {
            let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

static TASKBAR_CREATED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match lp.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_main(),
                WM_RBUTTONUP => menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_POPUP => {
            let req = POPUP_REQ.lock().unwrap().take();
            if let Some(r) = req {
                crate::popup::show(&r.title, &r.body, &r.code, r.png.as_deref());
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            match wp.0 as i32 {
                HK_PRIVACY => crate::host::toggle_privacy(),
                HK_REPLAY => replay_pressed(),
                _ => {}
            }
            if let Some(ctx) = CTX.get() {
                ctx.request_repaint();
            }
            LRESULT(0)
        }
        // A tela mudou de modo (resolução, jogo entrando/saindo da tela cheia, monitor ligado/desligado):
        // redesenha já e mais algumas vezes, sem esperar o vigia (com placas NVIDIA a janela pode
        // ficar branca depois disso).
        windows::Win32::UI::WindowsAndMessaging::WM_DISPLAYCHANGE => {
            FORCE_UNTIL_MS.store(now_ms() + 5000, Ordering::Relaxed);
            force_redraw();
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_TIMER => {
            sync_hotkeys(hwnd);
            if now_ms() < FORCE_UNTIL_MS.load(Ordering::Relaxed) {
                force_redraw();
            }
            kick_if_stalled();
            let nid = notify_data(hwnd, &tooltip());
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            LRESULT(0)
        }
        // O Explorer reiniciou: o ícone precisa ser criado de novo.
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            add_icon(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn run() {
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("GameStreamTray");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("GameStream tray"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, inst, None) else {
            return;
        };
        TRAY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        add_icon(hwnd);
        SetTimer(hwnd, 1, 1000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let nid = notify_data(hwnd, "");
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// Remove o ícone ao sair (senão ele fica "fantasma" até passar o mouse).
pub fn remove() {
    let h = TRAY_HWND.swap(0, Ordering::Relaxed);
    if h != 0 {
        let nid = notify_data(HWND(h as _), "");
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }
}

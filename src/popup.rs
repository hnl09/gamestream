//! Aviso do GameStream: uma janelinha no canto da tela ("Fulano está ao vivo"). É sempre o aviso
//! do próprio app (não a notificação do Windows): aparece igual para todo mundo, mesmo com as
//! notificações do Windows desligadas ou no "Não incomodar".
//!
//! Não rouba o foco (nem do jogo, nem do mouse), não aparece na barra de tarefas e some sozinha em
//! ~10 s (fica enquanto o mouse estiver em cima). Clique: abre o GameStream entrando na sala.
//! Clique no ✕: fecha. Roda na thread do ícone da bandeja (que tem o laço de mensagens).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::{
    core::w,
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, CreateEllipticRgn, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
            RoundRect, SelectClipRgn, SelectObject, SetBkMode, HBRUSH, SetTextColor, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_QUALITY,
            DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_WORDBREAK, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, HDC, HGDIOBJ,
            OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForSystem,
            Shell::{
                SHQueryUserNotificationState, QUNS_ACCEPTS_NOTIFICATIONS, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DrawIconEx, GetClientRect, GetCursorPos, GetWindowRect,
                KillTimer, LoadCursorW, RegisterClassW, SetTimer, SetWindowPos, ShowWindow, SystemParametersInfoW, DI_NORMAL,
                HICON, HWND_TOPMOST, IDC_HAND, SPI_GETWORKAREA, SWP_NOACTIVATE, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
                WM_LBUTTONUP, WM_PAINT, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
};

/// Dá para mostrar o aviso agora? Não com um jogo em tela cheia exclusiva ou em modo
/// apresentação: uma janela por cima poderia minimizar o jogo (o aviso espera).
pub fn can_show_now() -> bool {
    let st = unsafe { SHQueryUserNotificationState() }.unwrap_or(QUNS_ACCEPTS_NOTIFICATIONS);
    st != QUNS_RUNNING_D3D_FULL_SCREEN && st != QUNS_PRESENTATION_MODE
}

struct Shown {
    hwnd: isize,
    title: String,
    body: String,
    code: String,
    icon: isize,
    until: Instant,
}

static CURRENT: Mutex<Option<Shown>> = Mutex::new(None);
const SHOW_FOR: Duration = Duration::from_secs(10);

fn scale() -> f32 {
    unsafe { GetDpiForSystem() as f32 / 96.0 }
}

fn px(v: f32) -> i32 {
    (v * scale()).round() as i32
}

/// Mostra (ou troca) o aviso. Chamar na thread da bandeja.
pub fn show(title: &str, body: &str, code: &str, png: Option<&[u8]>) {
    close();
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("GameStreamPopup");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            // Fundo escuro: se o Windows mostrar a janela antes do primeiro desenho, fica escura (e
            // não branca).
            hbrBackground: class_brush(),
            ..Default::default()
        };
        RegisterClassW(&wc); // falha se já registrada: tudo bem
        let (w, h) = (px(420.0), px(92.0));
        let mut wa = RECT::default();
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut RECT as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let (x, y) = (wa.right - w - px(16.0), wa.bottom - h - px(16.0));
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            // Não pode ser "GameStream": a janela principal é achada por esse título (ver tray.rs).
            w!("GameStream - aviso"),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            inst,
            None,
        ) else {
            return;
        };
        // Cantos arredondados no Windows 11.
        {
            use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
            let pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as _, std::mem::size_of_val(&pref) as u32);
        }
        let icon = crate::tray::big_icon(png, px(52.0));
        *CURRENT.lock().unwrap() = Some(Shown {
            hwnd: hwnd.0 as isize,
            title: title.to_string(),
            body: body.to_string(),
            code: code.to_string(),
            icon: icon.0 as isize,
            until: Instant::now() + SHOW_FOR,
        });
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, 1, 300, None);
    }
    if crate::settings::sounds() {
        crate::sounds::play(crate::sounds::Sound::Join);
    }
}

/// Pincel do fundo da classe, criado uma vez só (a classe é registrada uma vez por execução).
fn class_brush() -> HBRUSH {
    static BRUSH: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    HBRUSH(*BRUSH.get_or_init(|| unsafe { CreateSolidBrush(rgb(0x1e, 0x1f, 0x26)).0 as isize }) as _)
}

pub fn close() {
    let cur = CURRENT.lock().unwrap().take();
    if let Some(s) = cur {
        unsafe {
            let _ = DestroyWindow(HWND(s.hwnd as _));
            let _ = DestroyIcon(HICON(s.icon as _));
        }
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

fn font(size: f32, weight: u32) -> HGDIOBJ {
    unsafe {
        HGDIOBJ(
            CreateFontW(
                -px(size),
                0,
                0,
                0,
                weight as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                DEFAULT_QUALITY.0 as u32,
                FF_DONTCARE.0 as u32,
                w!("Segoe UI"),
            )
            .0,
        )
    }
}

fn text(hdc: HDC, s: &str, mut r: RECT, flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT) {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        DrawTextW(hdc, &mut v, &mut r, flags | DT_NOPREFIX);
    }
}

/// Área do ✕ (canto superior direito).
fn close_box(w: i32) -> RECT {
    RECT { left: w - px(34.0), top: 0, right: w, bottom: px(30.0) }
}

fn paint(hwnd: HWND) {
    let guard = CURRENT.lock().unwrap();
    let Some(s) = guard.as_ref().filter(|s| s.hwnd == hwnd.0 as isize) else {
        // Sem conteúdo (ainda): pinta só o fundo. Sem BeginPaint/EndPaint o Windows pediria para
        // pintar de novo para sempre, e a janela ficaria branca.
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let bg = CreateSolidBrush(rgb(0x1e, 0x1f, 0x26));
            FillRect(hdc, &rc, bg);
            let _ = DeleteObject(HGDIOBJ(bg.0));
            let _ = EndPaint(hwnd, &ps);
        }
        return;
    };
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right, rc.bottom);

        // Fundo, borda e a faixa de destaque.
        let bg = CreateSolidBrush(rgb(0x1e, 0x1f, 0x26));
        FillRect(hdc, &rc, bg);
        let pen = CreatePen(PS_SOLID, px(1.0).max(1), rgb(0x3a, 0x3c, 0x48));
        let old_pen = SelectObject(hdc, pen);
        let old_brush = SelectObject(hdc, bg);
        let _ = RoundRect(hdc, 0, 0, w, h, px(16.0), px(16.0));
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let accent = CreateSolidBrush(rgb(0x7c, 0x5c, 0xff));
        FillRect(hdc, &RECT { left: 0, top: px(14.0), right: px(4.0), bottom: h - px(14.0) }, accent);

        // Foto redonda.
        let (ax, ay, asz) = (px(18.0), (h - px(52.0)) / 2, px(52.0));
        let clip = CreateEllipticRgn(ax, ay, ax + asz + 1, ay + asz + 1);
        SelectClipRgn(hdc, clip);
        let _ = DrawIconEx(hdc, ax, ay, HICON(s.icon as _), asz, asz, 0, None, DI_NORMAL);
        SelectClipRgn(hdc, None);

        // Textos.
        SetBkMode(hdc, TRANSPARENT);
        let tx = ax + asz + px(14.0);
        let f_title = font(16.0, FW_SEMIBOLD.0);
        let old_font = SelectObject(hdc, f_title);
        SetTextColor(hdc, rgb(0xf2, 0xf2, 0xf5));
        text(hdc, &s.title, RECT { left: tx, top: px(16.0), right: w - px(36.0), bottom: px(40.0) }, DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS);
        let f_body = font(13.0, FW_NORMAL.0);
        SelectObject(hdc, f_body);
        SetTextColor(hdc, rgb(0xb4, 0xb8, 0xc8));
        text(hdc, &s.body, RECT { left: tx, top: px(42.0), right: w - px(16.0), bottom: h - px(8.0) }, DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS);
        let f_x = font(14.0, FW_NORMAL.0);
        SelectObject(hdc, f_x);
        SetTextColor(hdc, rgb(0x8a, 0x8e, 0x9e));
        text(hdc, "✕", close_box(w), windows::Win32::Graphics::Gdi::DT_CENTER | DT_SINGLELINE | windows::Win32::Graphics::Gdi::DT_VCENTER);
        SelectObject(hdc, old_font);

        for o in [HGDIOBJ(bg.0), HGDIOBJ(pen.0), HGDIOBJ(accent.0), HGDIOBJ(clip.0), f_title, f_body, f_x] {
            let _ = DeleteObject(o);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            // Some depois de ~10 s; enquanto o mouse estiver em cima, espera.
            let mut pt = POINT::default();
            let mut r = RECT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = GetWindowRect(hwnd, &mut r);
            let hover = pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom;
            let expired = {
                let mut g = CURRENT.lock().unwrap();
                match g.as_mut() {
                    Some(s) if hover => {
                        s.until = Instant::now() + Duration::from_secs(3);
                        false
                    }
                    Some(s) => Instant::now() >= s.until,
                    None => true,
                }
            };
            if expired {
                let _ = KillTimer(hwnd, 1);
                close();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            let (x, y) = ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let cb = close_box(rc.right);
            let on_close = msg == WM_RBUTTONUP || (x >= cb.left && x < cb.right && y >= cb.top && y < cb.bottom);
            let code = CURRENT.lock().unwrap().as_ref().map(|s| s.code.clone());
            close();
            if !on_close {
                if let Some(code) = code {
                    *crate::link::PENDING.lock().unwrap() = Some(code);
                }
                crate::tray::show_main();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

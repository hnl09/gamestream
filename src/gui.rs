//! Interface gráfica (egui): aba Transmitir e aba Assistir.

use std::{collections::HashMap, sync::Arc, time::Duration};

use eframe::egui::{self, Align, Color32, Layout, RichText, Stroke};
use egui_phosphor::regular as icon;
use tokio::{sync::oneshot, task::JoinHandle};

use crate::{
    audio::{self, AudioSel},
    host, net,
    sources::{self, MonitorInfo, Source, WindowInfo},
    state::{self, ViewPhase},
    viewer,
};

/// Paleta de cores e formas do tema atual.
#[derive(Clone, Copy)]
struct Palette {
    accent: Color32,
    /// Texto em cima de um botão/realce com a cor de destaque.
    on_accent: Color32,
    live: Color32,
    ok: Color32,
    bg: Color32,
    card: Color32,
    border: Color32,
    muted: Color32,
    header: Color32,
    input: Color32,
    widget: Color32,
    widget_hover: Color32,
    text: Color32,
    /// Tema claro (o resto do egui usa as cores claras).
    light: bool,
    /// Arredondamento dos cards (os demais elementos usam proporções dele).
    radius: f32,
}

fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

#[allow(clippy::too_many_arguments)]
fn palette(
    accent: u32,
    on_accent: u32,
    live: u32,
    ok: u32,
    bg: u32,
    card: u32,
    border: u32,
    muted: u32,
    header: u32,
    input: u32,
    widget: u32,
    widget_hover: u32,
    text: u32,
    light: bool,
    radius: f32,
) -> Palette {
    Palette {
        accent: hex(accent),
        on_accent: hex(on_accent),
        live: hex(live),
        ok: hex(ok),
        bg: hex(bg),
        card: hex(card),
        border: hex(border),
        muted: hex(muted),
        header: hex(header),
        input: hex(input),
        widget: hex(widget),
        widget_hover: hex(widget_hover),
        text: hex(text),
        light,
        radius,
    }
}

fn pal() -> Palette {
    pal_of(crate::settings::theme())
}

fn pal_of(t: crate::settings::Theme) -> Palette {
    use crate::settings::Theme;
    //                                  destaque  texto nele ao vivo   online    fundo     cartão    borda     apagado   barra     campo     botão     botão+    texto
    match t {
        // Grafite: cinza-grafite com laranja vivo (o tema original do GameStream).
        Theme::Grafite => palette(0xff6b3d, 0x1a0d07, 0xff3b5c, 0x3ddc97, 0x121316, 0x1b1d22, 0x2a2d34, 0x8b8f99, 0x0d0e10, 0x0f1013, 0x262930, 0x31353d, 0xececef, false, 10.0),
        Theme::Dracula => palette(0xbd93f9, 0x21222c, 0xff5555, 0x50fa7b, 0x282a36, 0x343746, 0x44475a, 0x7a86b6, 0x21222c, 0x21222c, 0x44475a, 0x515469, 0xf8f8f2, false, 8.0),
        Theme::TokyoNight => palette(0x7aa2f7, 0x16161e, 0xf7768e, 0x9ece6a, 0x1a1b26, 0x24283b, 0x2f3549, 0x737aa2, 0x16161e, 0x16161e, 0x2f3549, 0x3b4261, 0xc0caf5, false, 8.0),
        Theme::Catppuccin => palette(0xcba6f7, 0x1e1e2e, 0xf38ba8, 0xa6e3a1, 0x1e1e2e, 0x313244, 0x45475a, 0x9399b2, 0x181825, 0x181825, 0x45475a, 0x585b70, 0xcdd6f4, false, 12.0),
        Theme::Gruvbox => palette(0xfe8019, 0x1d2021, 0xfb4934, 0xb8bb26, 0x282828, 0x3c3836, 0x504945, 0xa89984, 0x1d2021, 0x1d2021, 0x504945, 0x665c54, 0xebdbb2, false, 4.0),
        Theme::Nord => palette(0x88c0d0, 0x2e3440, 0xbf616a, 0xa3be8c, 0x2e3440, 0x3b4252, 0x4c566a, 0x9aa5b8, 0x272c36, 0x272c36, 0x434c5e, 0x4c566a, 0xeceff4, false, 8.0),
        Theme::RosePine => palette(0xebbcba, 0x191724, 0xeb6f92, 0x9ccfd8, 0x191724, 0x1f1d2e, 0x26233a, 0x908caa, 0x14121f, 0x14121f, 0x26233a, 0x393552, 0xe0def4, false, 10.0),
        Theme::Latte => palette(0x8839ef, 0xffffff, 0xd20f39, 0x40a02b, 0xeff1f5, 0xffffff, 0xdce0e8, 0x7c7f93, 0xe6e9ef, 0xe6e9ef, 0xdce0e8, 0xccd0da, 0x4c4f69, true, 10.0),
    }
}

/// Amarelo de aviso (mais escuro no tema claro, para dar para ler).
fn warn_color() -> Color32 {
    if pal().light {
        Color32::from_rgb(178, 98, 0)
    } else {
        Color32::from_rgb(255, 190, 90)
    }
}

/// Cor de texto legível em cima de `fill` (escuro em cores claras, branco em cores escuras).
fn on(fill: Color32) -> Color32 {
    if fill == pal().accent {
        return pal().on_accent;
    }
    let l = 0.2126 * fill.r() as f32 + 0.7152 * fill.g() as f32 + 0.0722 * fill.b() as f32;
    if l > 150.0 {
        Color32::from_rgb(20, 20, 24)
    } else {
        Color32::WHITE
    }
}

/// Abre a interface. `join` = código de sala vindo de um link (entra direto na sala).
/// `hidden` = começa só na bandeja (iniciado junto com o Windows).
/// Começou só na bandeja: o eframe mostra a janela depois do 1º quadro; ela é escondida no 2º.
static START_HIDDEN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn run(join: Option<String>, hidden: bool) -> eframe::Result<()> {
    if hidden {
        START_HIDDEN.store(2, std::sync::atomic::Ordering::Relaxed);
    }
    if join.is_some() {
        *crate::link::PENDING.lock().unwrap() = join;
    }
    crate::link::register_scheme();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("GameStream")
        .with_inner_size([760.0, 820.0])
        .with_min_inner_size([600.0, 560.0])
        .with_visible(!hidden)
        .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).unwrap_or_default());
    // Testes automatizados: abre num lugar fixo ("x,y") e sem pegar o foco (não atrapalha quem está
    // usando o PC, nem um jogo aberto em outro monitor).
    if let Some((x, y)) = std::env::var("GAMESTREAM_TEST_WINDOW").ok().and_then(|v| {
        let (x, y) = v.split_once(',')?;
        Some((x.trim().parse::<f32>().ok()?, y.trim().parse::<f32>().ok()?))
    }) {
        viewport = viewport.with_position([x, y]).with_active(false);
    }
    install_gpu_recovery();
    // Desenho da janela: DirectX 12 (padrão; estável com placas NVIDIA e com jogos entrando e saindo
    // da tela cheia) ou OpenGL (modo de compatibilidade, em Ajustes, ou se o DirectX falhar).
    let use_gl = std::env::var("GAMESTREAM_RENDERER").as_deref() == Ok("glow") || crate::settings::opengl_ui();
    let mut opts = eframe::NativeOptions { viewport, ..Default::default() };
    if use_gl {
        opts.renderer = eframe::Renderer::Glow;
    } else {
        opts.renderer = eframe::Renderer::Wgpu;
        opts.wgpu_options = eframe::egui_wgpu::WgpuConfiguration {
            supported_backends: eframe::wgpu::Backends::DX12,
            // A interface é leve: blocos de memória pequenos (o padrão reserva centenas de MB).
            device_descriptor: std::sync::Arc::new(|_adapter| eframe::wgpu::DeviceDescriptor {
                label: Some("GameStream"),
                required_features: eframe::wgpu::Features::default(),
                required_limits: eframe::wgpu::Limits { max_texture_dimension_2d: 8192, ..Default::default() },
                memory_hints: eframe::wgpu::MemoryHints::MemoryUsage,
            }),
            // Menos quadros na fila: menos memória e resposta mais rápida aos cliques.
            desired_maximum_frame_latency: Some(1),
            ..Default::default()
        };
    }
    crate::logfile::write(if use_gl { "[interface] desenho da janela: OpenGL" } else { "[interface] desenho da janela: DirectX 12" });
    let r = eframe::run_native(
        "GameStream",
        opts,
        Box::new(move |cc| {
            setup_fonts(&cc.egui_ctx);
            setup_style(&cc.egui_ctx);
            let app = App::new();
            // Recebe links abertos enquanto o app está aberto.
            app.rt.spawn(crate::link::serve(cc.egui_ctx.clone()));
            crate::tray::start(cc.egui_ctx.clone());
            // Avisa quando alguém das salas recentes começa a transmitir.
            crate::notify::start(cc.egui_ctx.clone());
            std::thread::spawn(crate::settings::apply_autostart_default);
            Ok(Box::new(app))
        }),
    );
    if let (Err(e), false) = (&r, use_gl) {
        // O DirectX não funcionou nesta máquina: abre de novo com OpenGL (a janela não troca de
        // método de desenho depois de criada).
        crate::logfile::write(&format!("[interface] DirectX não funcionou ({e}); abrindo de novo com OpenGL."));
        crate::tray::remove();
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe).args(std::env::args().skip(1)).env("GAMESTREAM_RENDERER", "glow").spawn();
        }
        return Ok(());
    }
    r
}

/// A placa de vídeo pode ser reiniciada pelo Windows (o driver para de responder e volta: "TDR").
/// Todo programa que desenha nela perde o acesso; aqui isso aparecia como "Parent device is lost" e
/// o GameStream fechava. Agora ele reabre sozinho e retoma o que fazia: continua transmitindo, ou
/// volta para a sala que estava assistindo.
fn install_gpu_recovery() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        let msg = info.to_string().to_ascii_lowercase();
        let lost = ["device is lost", "device lost", "devicelost", "device_removed", "device removed", "device hung", "device_reset"]
            .iter()
            .any(|k| msg.contains(k));
        static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !lost || ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // O que estava acontecendo (sem esperar por travas: o app está caindo).
        let hosting = state::HOST.try_lock().map(|h| h.invite.is_some()).unwrap_or(false);
        let watching = state::VIEW.try_lock().map(|v| v.phase == ViewPhase::Connected).unwrap_or(false);
        let resume = if hosting {
            "host".to_string()
        } else if watching {
            crate::settings::recent().first().map(|r| format!("view:{}", r.code)).unwrap_or_default()
        } else {
            String::new()
        };
        crate::logfile::write(&format!(
            "[interface] a placa de vídeo foi reiniciada pelo Windows; reabrindo o GameStream{}.",
            if resume.is_empty() { String::new() } else { format!(" (retomando: {resume})") }
        ));
        if let Ok(exe) = std::env::current_exe() {
            let mut args: Vec<String> = std::env::args().skip(1).filter(|a| a != "--tray").collect();
            if crate::tray::is_hidden() {
                args.push("--tray".into());
            }
            let _ = std::process::Command::new(exe)
                .args(args)
                .env("GAMESTREAM_RECOVER", &resume)
                .env("GAMESTREAM_RECOVER_PID", std::process::id().to_string())
                .spawn();
        }
        crate::tray::remove();
        // Sai sem a janela de "o programa parou de funcionar": a cópia nova já está abrindo.
        std::process::exit(3);
    }));
}

/// Aberto pela recuperação acima: espera a cópia antiga fechar (ela segura a porta da
/// transmissão) e diz o que retomar.
fn take_recovery() -> Option<String> {
    let what = std::env::var("GAMESTREAM_RECOVER").ok()?;
    std::env::remove_var("GAMESTREAM_RECOVER");
    if let Some(pid) = std::env::var("GAMESTREAM_RECOVER_PID").ok().and_then(|p| p.parse::<u32>().ok()) {
        std::env::remove_var("GAMESTREAM_RECOVER_PID");
        for _ in 0..50 {
            let alive = crate::procaudio::processes().iter().any(|p| p.pid == pid);
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    crate::logfile::write(&format!("[interface] GameStream reaberto depois que a placa de vídeo reiniciou{}.", if what.is_empty() { String::new() } else { format!("; retomando ({what})") }));
    Some(what)
}

fn img_json(i: &crate::control::Image) -> serde_json::Value {
    serde_json::json!({ "b": i.brightness, "c": i.contrast, "s": i.saturation, "g": i.gamma })
}

/// Lista de presets de imagem. `cur` = None quer dizer "igual ao transmissor" (só para quem assiste).
/// Devolve Some(nova escolha) quando muda.
fn image_combo(ui: &mut egui::Ui, id: &str, cur: Option<crate::control::Image>, allow_host: bool) -> Option<Option<crate::control::Image>> {
    use crate::control::{Image, IMAGE_PRESETS};
    let text = match cur {
        None => crate::i18n::t("Igual ao transmissor").to_string(),
        Some(i) => i.describe().to_string(),
    };
    let mut out = None;
    egui::ComboBox::from_id_salt(id).selected_text(text).show_ui(ui, |ui| {
        if allow_host && ui.selectable_label(cur.is_none(), crate::i18n::t("Igual ao transmissor")).clicked() {
            out = Some(None);
        }
        for (pid, img) in IMAGE_PRESETS {
            if ui.selectable_label(cur == Some(img), Image::label(pid)).clicked() {
                out = Some(Some(img));
            }
        }
        let custom = cur.is_some_and(|i| i.preset_id().is_none());
        if ui.selectable_label(custom, Image::label("")).clicked() && !custom {
            out = Some(Some(cur.unwrap_or_default()));
        }
    });
    out
}

/// Ajuste fino (saturação, contraste, brilho, gama). Devolve o novo ajuste quando muda.
fn image_sliders(ui: &mut egui::Ui, cur: crate::control::Image) -> Option<crate::control::Image> {
    let mut img = cur;
    egui::CollapsingHeader::new(crate::i18n::t("Ajuste fino")).id_salt(ui.next_auto_id()).show(ui, |ui| {
        ui.add(egui::Slider::new(&mut img.saturation, -100..=100).text(crate::i18n::t("Saturação")));
        ui.add(egui::Slider::new(&mut img.contrast, -100..=100).text(crate::i18n::t("Contraste")));
        ui.add(egui::Slider::new(&mut img.brightness, -100..=100).text(crate::i18n::t("Brilho")));
        ui.add(egui::Slider::new(&mut img.gamma, -100..=100).text(crate::i18n::t("Gama")));
    });
    (img != cur).then_some(img)
}

/// Fonte do app (Inter, embutida) e os ícones (Phosphor). Uma vez, ao abrir.
fn setup_fonts(ctx: &egui::Context) {
    use egui::{FontData, FontFamily};
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("inter".into(), FontData::from_static(include_bytes!("../assets/fonts/Inter-Regular.ttf")));
    fonts.font_data.insert("inter-semibold".into(), FontData::from_static(include_bytes!("../assets/fonts/Inter-SemiBold.ttf")));
    // Inter primeiro; o resto (acentos raros, emojis das reações) cai nas fontes padrão do egui.
    let fallback = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "inter".into());
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    let mut semi = vec!["inter-semibold".to_string(), "phosphor".to_string()];
    semi.extend(fallback);
    fonts.families.insert(FontFamily::Name("semibold".into()), semi);
    ctx.set_fonts(fonts);
}

/// Texto em seminegrito (títulos, botões grandes, menu lateral).
fn semibold(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name("semibold".into()))
}

fn setup_style(ctx: &egui::Context) {
    let p = pal();
    let mut v = if p.light { egui::Visuals::light() } else { egui::Visuals::dark() };
    v.panel_fill = pal().bg;
    v.window_fill = pal().card;
    v.window_stroke = Stroke::new(1.0_f32, pal().border);
    v.extreme_bg_color = p.input;
    v.faint_bg_color = p.card;
    // Laranja (cor do tema) só no botão principal e no item ativo do menu: seleções são neutras.
    v.selection.bg_fill = p.widget_hover;
    v.selection.stroke = Stroke::new(1.0_f32, p.text);
    v.hyperlink_color = pal().accent;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
    v.widgets.hovered.weak_bg_fill = p.widget_hover;
    v.widgets.inactive.weak_bg_fill = p.widget;
    v.widgets.inactive.bg_fill = p.widget;
    // Contorno nos campos e caixas de seleção (senão somem em cima dos cartões).
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.widget_hover);
    v.widgets.hovered.bg_fill = p.widget_hover;
    v.widgets.active.weak_bg_fill = p.widget_hover;
    v.override_text_color = Some(p.text);
    v.widgets.inactive.rounding = egui::Rounding::same(p.radius * 0.6);
    v.widgets.hovered.rounding = egui::Rounding::same(p.radius * 0.6);
    v.widgets.active.rounding = egui::Rounding::same(p.radius * 0.6);
    ctx.set_visuals(v);
    // Fundo e ícones da janela no Windows (na troca de tema; na abertura, no primeiro quadro).
    crate::tray::polish_main_window(Some((p.bg.r(), p.bg.g(), p.bg.b())));

    let mut style = (*ctx.style()).clone();
    use egui::{FontId, TextStyle};
    style.text_styles.insert(TextStyle::Heading, FontId::proportional(22.0));
    style.text_styles.insert(TextStyle::Body, FontId::proportional(15.0));
    style.text_styles.insert(TextStyle::Button, FontId::proportional(15.0));
    style.text_styles.insert(TextStyle::Small, FontId::proportional(12.5));
    style.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.0));
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.slider_width = 260.0;
    ctx.set_style(style);
}

// ---------- componentes visuais ----------

/// Campo "Título da transmissão" (opcional): aparece no aviso para os amigos.
fn title_field(ui: &mut egui::Ui, title: &mut String, id: &str) {
    tall(ui);
    ui.horizontal(|ui| {
        ui.label(crate::tr!("\u{E324} Título:", "\u{E324} Title:"));
        let r = ui.add(
            egui::TextEdit::singleline(title)
                .id_salt(id)
                .char_limit(crate::activity::MAX_LEN)
                .hint_text(faded(&crate::tr!("opcional, ex.: Ranked até o diamante", "optional, e.g. Ranked grind")))
                .desired_width(f32::INFINITY),
        );
        if r.changed() {
            crate::activity::set_title(title);
        }
        r.on_hover_text(crate::tr!(
            "Aparece no aviso para quem já te assistiu. Vazio: mostra o jogo que estiver na tela (ou só \"ao vivo\"). No modo privacidade não aparece nada.",
            "Shown in the notice to people who have watched you. Empty: shows the game on screen (or just \"live\"). Nothing is shown in privacy mode."
        ));
    });
}

/// Item do menu lateral: só o ícone; o nome aparece ao passar o mouse (`badge` = bolinha com um número).
fn nav_item(ui: &mut egui::Ui, icon: &str, label: &str, selected: bool, badge: usize) -> egui::Response {
    let p = pal();
    let w = ui.available_width();
    // Id fixo pelo nome (ids automáticos se confundiam entre o menu de cima e o "Ajustes" embaixo).
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 48.0), egui::Sense::hover());
    let resp = ui.interact(rect, egui::Id::new(("nav-item", label)), egui::Sense::click());
    // Nome para leitores de tela (e automação), já que o botão é desenhado à mão.
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label));
    let col = if selected { p.accent } else if resp.hovered() { p.text } else { p.muted };
    let c = rect.center();
    ui.painter().text(c, egui::Align2::CENTER_CENTER, icon, egui::FontId::proportional(23.0), col);
    if badge > 0 {
        let c = c + egui::vec2(12.0, -11.0);
        ui.painter().circle_filled(c, 8.0, p.live);
        ui.painter().text(c, egui::Align2::CENTER_CENTER, badge.min(9).to_string(), semibold(10.0), Color32::WHITE);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text_at_pointer(label)
}

/// Miniatura de um tema (para escolher em Ajustes).
fn theme_swatch(ui: &mut egui::Ui, th: crate::settings::Theme, selected: bool) -> egui::Response {
    let p = pal_of(th);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(156.0, 96.0), egui::Sense::click());
    let painter = ui.painter();
    painter.rect_filled(rect, 10.0, p.bg);
    // Barra de cima, um "cartão" com amigo ao vivo e online, e um botão.
    let top = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 20.0));
    painter.rect_filled(top, egui::Rounding { nw: 10.0, ne: 10.0, sw: 0.0, se: 0.0 }, p.header);
    painter.circle_filled(top.left_center() + egui::vec2(11.0, 0.0), 4.5, p.accent);
    let c = egui::Rect::from_min_size(rect.min + egui::vec2(10.0, 28.0), egui::vec2(rect.width() - 20.0, 30.0));
    painter.rect_filled(c, (p.radius * 0.5).max(2.0), p.card);
    painter.circle_filled(c.left_center() + egui::vec2(12.0, 0.0), 7.0, p.accent.gamma_multiply(0.45));
    painter.rect_filled(egui::Rect::from_min_size(c.min + egui::vec2(25.0, 8.0), egui::vec2(46.0, 5.0)), 2.0, p.text.gamma_multiply(0.8));
    painter.rect_filled(egui::Rect::from_min_size(c.min + egui::vec2(25.0, 17.0), egui::vec2(30.0, 4.0)), 2.0, p.muted);
    painter.circle_filled(c.right_center() - egui::vec2(30.0, 0.0), 3.5, p.live);
    painter.circle_filled(c.right_center() - egui::vec2(18.0, 0.0), 3.5, p.ok);
    let b = egui::Rect::from_min_size(egui::pos2(rect.right() - 54.0, rect.bottom() - 26.0), egui::vec2(44.0, 16.0));
    painter.rect_filled(b, (p.radius * 0.4).max(2.0), p.accent);
    painter.text(egui::pos2(rect.left() + 10.0, rect.bottom() - 18.0), egui::Align2::LEFT_CENTER, th.label(), semibold(12.0), p.text);
    let (w, col) = if selected { (2.0_f32, pal().accent) } else if resp.hovered() { (1.5, pal().muted) } else { (1.0, pal().border) };
    painter.rect_stroke(rect, 10.0, Stroke::new(w, col));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Abas dentro de uma tela (texto com um risco embaixo). `items` = (rótulo, número no selo; 0 = sem selo).
fn sub_tabs(ui: &mut egui::Ui, cur: &mut u8, items: &[(String, usize)]) {
    let p = pal();
    let line = ui.painter().add(egui::Shape::Noop);
    let row = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 22.0;
            for (i, (label, badge)) in items.iter().enumerate() {
                let sel = *cur as usize == i;
                let size = ui.painter().layout_no_wrap(label.clone(), semibold(14.0), p.text).size();
                let extra = if *badge > 0 { 22.0 } else { 0.0 };
                let (rect, _) = ui.allocate_exact_size(egui::vec2(size.x + extra, 34.0), egui::Sense::hover());
                let r = ui.interact(rect, ui.id().with(("sub-tab", i)), egui::Sense::click());
                r.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, sel, label));
                let col = if sel || r.hovered() { p.text } else { p.muted };
                ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, label, semibold(14.0), col);
                if *badge > 0 {
                    let c = rect.right_center() - egui::vec2(8.0, 0.0);
                    ui.painter().circle_filled(c, 8.0, p.live);
                    ui.painter().text(c, egui::Align2::CENTER_CENTER, badge.min(&99).to_string(), semibold(10.0), Color32::WHITE);
                }
                if sel {
                    ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(2.0_f32, p.text));
                }
                if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    *cur = i as u8;
                }
            }
        })
        .response
        .rect;
    let end = egui::pos2(row.left() + ui.available_width(), row.bottom());
    ui.painter().set(line, egui::Shape::line_segment([row.left_bottom(), end], Stroke::new(1.0_f32, p.border)));
    ui.add_space(8.0);
}

/// Marca da última mensagem vista no chat (para contar as não lidas).
fn chat_tail(chat: &[crate::control::ChatMsg]) -> Option<(String, String)> {
    chat.last().map(|m| (m.id.clone(), m.text.clone()))
}

/// Mensagens de outras pessoas depois da última vista (reações não contam).
fn unread_chat(chat: &[crate::control::ChatMsg], me: &str, seen: &Option<(String, String)>) -> usize {
    let start = match seen {
        Some((id, text)) => chat.iter().rposition(|m| &m.id == id && &m.text == text).map_or(0, |i| i + 1),
        None => 0,
    };
    chat[start..].iter().filter(|m| !m.react && m.id != me && m.ping.is_none() && m.draw.is_none()).count()
}

/// Seção da tela: um título e o conteúdo, sem caixa em volta (o espaço separa uma da outra).
fn card(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    card_help(ui, title, "", add);
}

/// Seção com uma explicação que só aparece ao passar o mouse no "i" do título.
fn card_help(ui: &mut egui::Ui, title: &str, help: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.scope(|ui| {
        ui.set_width(ui.available_width());
        // Os títulos não levam ícone (os textos antigos traziam um na frente).
        let title = title.trim_start_matches(|c: char| ('\u{E000}'..='\u{F8FF}').contains(&c) || c == ' ');
        if !title.is_empty() {
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).font(semibold(15.0)));
                info(ui, help);
            });
            ui.add_space(2.0);
        }
        add(ui);
    });
    ui.add_space(18.0);
}

/// Texto de exemplo dentro de um campo vazio.
fn faded(text: &str) -> RichText {
    RichText::new(text).color(pal().muted)
}

/// Linhas mais altas: rótulos alinhados com os botões e campos ao lado (vale para o resto deste `ui`).
fn tall(ui: &mut egui::Ui) {
    ui.spacing_mut().interact_size.y = 30.0;
}

/// "i" discreto: a explicação aparece ao passar o mouse (vazio = não desenha nada).
fn info(ui: &mut egui::Ui, text: &str) {
    if !text.is_empty() {
        ui.label(RichText::new(icon::INFO).size(15.0).color(pal().muted)).on_hover_text(text);
    }
}

/// Botões sem fundo nem borda até passar o mouse (vale para o resto deste `ui`).
fn quiet(ui: &mut egui::Ui) {
    let w = &mut ui.visuals_mut().widgets;
    w.inactive.weak_bg_fill = Color32::TRANSPARENT;
    w.inactive.bg_stroke = Stroke::NONE;
    w.hovered.bg_stroke = Stroke::NONE;
    w.active.bg_stroke = Stroke::NONE;
    w.open.bg_stroke = Stroke::NONE;
}

/// Botão só com ícone; o nome aparece ao passar o mouse. Use dentro de um `ui` com `quiet`.
fn icon_button(ui: &mut egui::Ui, ic: &str, name: &str) -> egui::Response {
    let r = ui.add(egui::Button::new(RichText::new(ic).size(19.0)).min_size(egui::vec2(36.0, 34.0)));
    r.named(name)
}

/// Nome de um botão só com ícone: para leitores de tela e ao passar o mouse.
trait Named {
    fn named(self, name: &str) -> Self;
}

impl Named for egui::Response {
    fn named(self, name: &str) -> Self {
        self.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name));
        self.on_hover_text(name)
    }
}

/// Linha clicável de opção: ícone, nome e, à direita, o que está escolhido. Devolve true no clique.
fn row(ui: &mut egui::Ui, ic: &str, label: &str, value: &str, open: bool) -> bool {
    let p = pal();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 46.0), egui::Sense::hover());
    let resp = ui.interact(rect, egui::Id::new(("option-row", label)), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::CollapsingHeader, true, open, format!("{label}: {value}")));
    let painter = ui.painter();
    if resp.hovered() {
        painter.rect_filled(rect, p.radius * 0.6, p.widget.gamma_multiply(0.45));
    }
    let y = rect.center().y;
    let body = egui::FontId::proportional(15.0);
    painter.text(egui::pos2(rect.left() + 8.0, y), egui::Align2::LEFT_CENTER, ic, egui::FontId::proportional(18.0), p.muted);
    let name = painter.text(egui::pos2(rect.left() + 38.0, y), egui::Align2::LEFT_CENTER, label, body.clone(), p.text);
    let caret = if open { icon::CARET_DOWN } else { icon::CARET_RIGHT };
    painter.text(egui::pos2(rect.right() - 8.0, y), egui::Align2::RIGHT_CENTER, caret, egui::FontId::proportional(14.0), p.muted);
    // O valor corta com "…" quando não cabe (nomes de janelas e dispositivos são longos).
    let mut job = egui::text::LayoutJob::simple_singleline(value.to_string(), body, p.muted);
    job.wrap = egui::text::TextWrapping::truncate_at_width((rect.right() - 32.0 - name.right() - 24.0).max(40.0));
    let g = painter.layout_job(job);
    painter.galley(egui::pos2(rect.right() - 30.0 - g.size().x, y - g.size().y / 2.0), g, p.muted);
    if !open {
        painter.hline(rect.x_range(), rect.bottom(), Stroke::new(1.0_f32, p.border));
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// Conteúdo de uma linha aberta, recuado até o nome da linha.
fn row_body(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none().inner_margin(egui::Margin { left: 38.0, right: 8.0, top: 2.0, bottom: 14.0 }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 8.0;
        tall(ui);
        add(ui);
    });
    let x = ui.max_rect().x_range();
    ui.painter().hline(x, ui.cursor().top(), Stroke::new(1.0_f32, pal().border));
}

/// Botão discreto para parar a transmissão: só o texto em vermelho, com uma borda fina.
fn leave_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.vertical_centered(|ui| {
        ui.add(
            egui::Button::new(RichText::new(text).font(semibold(14.0)).color(pal().live))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::new(1.0_f32, pal().border))
                .min_size(egui::vec2(190.0, 36.0)),
        )
    })
    .inner
}

fn hint(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).small().color(pal().muted));
}

fn big_button(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    ui.add_sized(
        [ui.available_width(), 46.0],
        egui::Button::new(RichText::new(text).font(semibold(16.0)).color(on(color)))
            .fill(color)
            .rounding(pal().radius * 0.8),
    )
}


fn error_box(ui: &mut egui::Ui, msg: &str) {
    egui::Frame::none()
        .fill(if pal().light { Color32::from_rgb(253, 232, 234) } else { Color32::from_rgb(60, 24, 28) })
        .stroke(Stroke::new(1.0_f32, pal().live))
        .rounding(pal().radius * 0.8)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(format!("\u{E4E0}  {msg}")).color(if pal().light { pal().live } else { Color32::from_rgb(255, 200, 200) }));
        });
    ui.add_space(10.0);
}

/// Texto com uma bolinha na frente (desenhada: a fonte padrão não tem "●", que vira um quadrado).
fn dot_label(ui: &mut egui::Ui, text: RichText, color: Color32) -> egui::Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let h = ui.text_style_height(&egui::TextStyle::Body).min(14.0);
        let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, h), egui::Sense::hover());
        ui.painter().circle_filled(r.center(), 3.5, color);
        ui.label(text.color(color));
    })
    .response
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.25))
        .stroke(Stroke::new(1.0_f32, color))
        .rounding(pal().radius * 2.0)
        .inner_margin(egui::Margin::symmetric(10.0, 3.0))
        .show(ui, |ui| {
            // Desenhado à mão: funciona igual em layouts da esquerda ou da direita.
            let font = egui::TextStyle::Small.resolve(ui.style());
            let galley = ui.painter().layout_no_wrap(text.to_string(), font, color);
            let size = egui::vec2(14.0 + galley.size().x, galley.size().y.max(10.0));
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            // Bolinha pulsando (a fonte padrão não tem "●").
            let t = ui.input(|i| i.time);
            let a = 0.55 + 0.45 * ((t * 3.0).sin() as f32).abs();
            ui.painter().circle_filled(egui::pos2(rect.left() + 4.0, rect.center().y), 4.0, color.gamma_multiply(a));
            ui.painter().galley(egui::pos2(rect.left() + 14.0, rect.center().y - galley.size().y / 2.0), galley, color);
        });
}

/// Gráfico de linha simples (últimos minutos). `extra` = segunda série (tracejada), ex.: o alvo.
fn line_chart(ui: &mut egui::Ui, title: &str, unit: &str, values: &[f32], color: Color32, extra: Option<(&[f32], Color32)>) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 74.0), egui::Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, pal().radius * 0.6, pal().input);
    let cur = values.last().copied().unwrap_or(0.0);
    let font = egui::FontId::proportional(12.0);
    p.text(rect.left_top() + egui::vec2(8.0, 5.0), egui::Align2::LEFT_TOP, title, font.clone(), pal().muted);
    let cur_txt = if cur >= 10.0 || cur == cur.trunc() { format!("{cur:.0} {unit}") } else { format!("{cur:.1} {unit}") };
    p.text(rect.right_top() + egui::vec2(-8.0, 5.0), egui::Align2::RIGHT_TOP, cur_txt, font.clone(), color);
    let max = values
        .iter()
        .chain(extra.map(|(e, _)| e).unwrap_or(&[]).iter())
        .copied()
        .fold(0.0f32, f32::max)
        .max(1.0)
        * 1.15;
    let plot = egui::Rect::from_min_max(rect.left_top() + egui::vec2(6.0, 22.0), rect.right_bottom() - egui::vec2(6.0, 6.0));
    p.text(plot.left_top() + egui::vec2(2.0, -1.0), egui::Align2::LEFT_TOP, format!("{max:.0}"), egui::FontId::proportional(9.0), pal().muted);
    // Janela de tempo: pelo menos 60 amostras (o gráfico já começa largo) e no máximo o histórico.
    let span = values.len().clamp(60, state::HISTORY);
    let to_pts = |vals: &[f32]| -> Vec<egui::Pos2> {
        let vals = &vals[vals.len().saturating_sub(span)..];
        let n = span.max(2) as f32 - 1.0;
        let off = span.saturating_sub(vals.len()) as f32;
        vals.iter()
            .enumerate()
            .map(|(i, v)| egui::pos2(plot.left() + (off + i as f32) / n * plot.width(), plot.bottom() - (v / max).clamp(0.0, 1.0) * plot.height()))
            .collect()
    };
    if let Some((e, c)) = extra {
        let pts = to_pts(e);
        for seg in pts.windows(2).step_by(2) {
            p.line_segment([seg[0], seg[1]], Stroke::new(1.0_f32, c));
        }
    }
    let pts = to_pts(values);
    if pts.len() >= 2 {
        // Preenchimento sob a linha: um trapézio (convexo) por trecho.
        for seg in pts.windows(2) {
            let quad = vec![seg[0], seg[1], egui::pos2(seg[1].x, plot.bottom()), egui::pos2(seg[0].x, plot.bottom())];
            p.add(egui::Shape::convex_polygon(quad, color.gamma_multiply(0.12), Stroke::NONE));
        }
        p.add(egui::Shape::line(pts, Stroke::new(1.6_f32, color)));
    } else {
        p.text(plot.center(), egui::Align2::CENTER_CENTER, crate::i18n::t("coletando dados..."), font, pal().muted);
    }
}

/// Cor estável para o avatar padrão (a partir do nome).
fn name_color(name: &str) -> Color32 {
    let h = name.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    let hue = (h % 360) as f32 / 360.0;
    egui::ecolor::Hsva::new(hue, 0.55, 0.75, 1.0).into()
}

/// Avatar redondo: a foto, ou a inicial do nome sobre uma cor.
fn avatar_circle(ui: &mut egui::Ui, tex: Option<&egui::TextureHandle>, name: &str, size: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    match tex {
        Some(t) => {
            egui::Image::new(t).rounding(size / 2.0).paint_at(ui, rect);
        }
        None => {
            ui.painter().circle_filled(rect.center(), size / 2.0, name_color(name));
            let initial: String = name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".into());
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                initial,
                egui::FontId::proportional(size * 0.5),
                Color32::WHITE,
            );
        }
    }
    resp
}

/// Texturas dos avatares (recriadas só quando a imagem muda).
#[derive(Default)]
struct AvatarCache {
    tex: HashMap<String, (usize, egui::TextureHandle)>,
}

impl AvatarCache {
    fn get(&mut self, ctx: &egui::Context, key: &str, png: Option<&Arc<Vec<u8>>>) -> Option<egui::TextureHandle> {
        let png = png?;
        let stamp = Arc::as_ptr(png) as usize ^ png.len();
        if let Some((s, t)) = self.tex.get(key) {
            if *s == stamp {
                return Some(t.clone());
            }
        }
        let (size, rgba) = crate::avatar::decode_rgba(png)?;
        let img = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
        let t = ctx.load_texture(format!("avatar-{key}"), img, egui::TextureOptions::LINEAR);
        self.tex.insert(key.to_string(), (stamp, t.clone()));
        Some(t)
    }
}

/// Lista de mensagens do chat com avatar, mais o campo de texto e as reações.
/// Devolve Some(texto) para enviar ou a reação clicada (como "react:🔥").
fn chat_box(
    ui: &mut egui::Ui,
    cache: &mut AvatarCache,
    ns: &str,
    chat: &[crate::control::ChatMsg],
    avatars: &HashMap<String, Arc<Vec<u8>>>,
    input: &mut String,
) -> Option<String> {
    let mut out = None;
    // Ocupa o que sobra da janela (o campo de texto fica embaixo, sem precisar rolar a página).
    let height = (ui.clip_rect().bottom() - ui.cursor().top() - 64.0).clamp(140.0, 900.0);
    egui::ScrollArea::vertical().max_height(height).min_scrolled_height(height).auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
        if chat.is_empty() {
            hint(ui, &crate::tr!("Nenhuma mensagem ainda.", "No messages yet."));
        }
        for m in chat.iter().rev().take(80).rev() {
            ui.horizontal_wrapped(|ui| {
                let tex = cache.get(ui.ctx(), &format!("{ns}:{}", m.id), avatars.get(&m.id));
                avatar_circle(ui, tex.as_ref(), &m.from, 20.0);
                ui.label(RichText::new(&m.from).font(semibold(14.5)));
                if m.react {
                    ui.label(RichText::new(&m.text).size(18.0));
                } else {
                    ui.label(RichText::new(&m.text).color(pal().text.gamma_multiply(0.85)));
                }
            });
        }
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let edit = ui
            .add(
                egui::TextEdit::singleline(input)
                    .char_limit(200)
                    .margin(egui::Margin::symmetric(10.0, 8.0))
                    .hint_text(faded(&crate::tr!("Mensagem", "Message")))
                    .desired_width(ui.available_width() - 124.0),
            )
            .on_hover_text(crate::tr!(
                "As mensagens e reações aparecem também em cima do vídeo, para todos. Enter na janela do vídeo também abre o chat.",
                "Messages and reactions also show over the video, for everyone. Enter in the video window opens the chat too."
            ));
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        quiet(ui);
        ui.menu_button(RichText::new(icon::SMILEY).size(19.0), |ui| {
            ui.horizontal(|ui| {
                for r in crate::control::REACTIONS {
                    if ui.add(egui::Button::new(RichText::new(r).size(18.0)).min_size(egui::vec2(38.0, 32.0))).clicked() {
                        out = Some(format!("react:{r}"));
                        ui.close_menu();
                    }
                }
            });
        })
        .response
        .named(&crate::tr!("Reações", "Reactions"));
        if (icon_button(ui, icon::PAPER_PLANE_RIGHT, crate::i18n::t("Enviar")).clicked() || enter) && !input.trim().is_empty() {
            out = Some(std::mem::take(input));
            edit.request_focus();
        }
    });
    out
}

// ---------- app ----------

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Host,
    View,
    Recordings,
    Settings,
}

#[derive(PartialEq, Clone, Copy)]
enum SrcKind {
    Monitor,
    Window,
}

struct Task {
    stop: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
}

impl Task {
    fn running(&self) -> bool {
        !self.handle.is_finished()
    }
    fn stop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }
}

/// Foto do monitor para a miniatura de Transmitir (tirada em segundo plano).
#[derive(Default)]
struct MonitorShot {
    busy: bool,
    last: isize,
    when: Option<std::time::Instant>,
    img: Option<(isize, [usize; 2], Vec<u8>)>,
}

struct App {
    rt: tokio::runtime::Runtime,
    tab: Tab,
    /// Aba aberta dentro da tela "ao vivo" (transmitindo / assistindo) e a última mensagem lida do chat.
    host_sub: u8,
    /// Linha de opção aberta em Transmitir (uma por vez).
    host_row: Option<u8>,
    /// Entrou numa sala com a conexão atual (para limpar o código ao sair).
    was_in_room: bool,
    /// Miniatura do monitor escolhido: a foto pedida em segundo plano e a textura (por HMONITOR).
    mon_thumb: Arc<std::sync::Mutex<MonitorShot>>,
    mon_tex: Option<(isize, egui::TextureHandle)>,
    view_sub: u8,
    host_chat_seen: Option<(String, String)>,
    view_chat_seen: Option<(String, String)>,
    /// Vídeos na pasta de gravações (lida de tempos em tempos): (quando, [(arquivo, bytes, data)]).
    rec_files: (std::time::Instant, Vec<(std::path::PathBuf, u64, u64)>),
    /// Miniaturas dos vídeos (None = ainda não existe) e quando foram conferidas.
    thumbs: HashMap<std::path::PathBuf, Option<egui::TextureHandle>>,
    thumbs_checked: std::time::Instant,
    show_log: bool,
    // host
    src_kind: SrcKind,
    last_src_kind: SrcKind,
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    sel_monitor: usize,
    sel_window: Option<(isize, String)>,
    out_devices: Vec<String>,
    in_devices: Vec<String>,
    audio: bool,
    audio_sel: AudioSel,
    audio_apps: Vec<(u32, String)>,
    mic: Option<String>,
    auto_bitrate: bool,
    bitrate: u32,
    fps: u32,
    upnp: bool,
    encoder: String,
    password: String,
    friends: u32,
    approval: bool,
    speed: Option<std::sync::Arc<std::sync::Mutex<Option<Result<f64, String>>>>>,
    preview: bool,
    follow_game: bool,
    /// Título da transmissão (opcional) que aparece no aviso para os amigos.
    stream_title: String,
    audio_delay: u32,
    host_image: crate::control::Image,
    view_image: Option<crate::control::Image>,
    win_refreshed: std::time::Instant,
    host_task: Option<Task>,
    live_desc: String,
    tray_hint_shown: bool,
    autostart: Option<bool>,
    // viewer
    invite: String,
    view_password: String,
    view_out: Option<String>,
    volume: f32,
    muted: bool,
    view_task: Option<Task>,
    reply_input: String,
    reply_msg: Option<(bool, String)>,
    // chat e perfil
    chat_input: String,
    avatars: AvatarCache,
    profile_open: bool,
    nick_edit: String,
    profile_msg: Option<(bool, String)>,
    my_avatar: Option<Arc<Vec<u8>>>,
    /// Fotos das salas recentes (código -> PNG), recarregadas de tempos em tempos.
    recent_avatars: (std::time::Instant, HashMap<String, Arc<Vec<u8>>>),
    /// Tela inicial de atualização (como o Discord): verifica e instala antes de abrir o app.
    startup: Option<std::time::Instant>,
    /// Já mandou instalar a atualização (não repete).
    update_started: bool,
    /// Atualização automática suspensa nesta execução (proteção contra loop).
    update_blocked: bool,
    /// Última interação do usuário (atualização com o app aberto só depois de um tempo parado).
    last_input: std::time::Instant,
    /// Sala para entrar assim que a conexão atual terminar (link aberto enquanto assistia outra).
    join_after_stop: Option<String>,
    /// Câmeras do PC (listadas em segundo plano) e a escolhida.
    cam_devices: Arc<std::sync::Mutex<Option<Vec<String>>>>,
    cam_sel: String,
    /// Preferências já salvas (para gravar só quando algo muda) e quando mudou por último.
    saved_prefs: String,
    prefs_changed: Option<std::time::Instant>,
}

impl App {
    fn new() -> Self {
        let mut a = App {
            rt: tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio"),
            tab: Tab::Host,
            show_log: false,
            src_kind: SrcKind::Monitor,
            last_src_kind: SrcKind::Monitor,
            monitors: vec![],
            windows: vec![],
            sel_monitor: 0,
            sel_window: None,
            out_devices: vec![],
            in_devices: vec![],
            audio: true,
            audio_sel: AudioSel::AllExceptDiscord,
            audio_apps: vec![],
            mic: None,
            auto_bitrate: true,
            bitrate: 20,
            fps: 60,
            upnp: true,
            encoder: "auto".into(),
            password: String::new(),
            friends: 4,
            approval: true,
            speed: None,
            preview: true,
            follow_game: true,
            stream_title: String::new(),
            audio_delay: 0,
            host_image: crate::control::Image::default(),
            view_image: None,
            win_refreshed: std::time::Instant::now(),
            host_task: None,
            live_desc: String::new(),
            tray_hint_shown: false,
            autostart: None,
            invite: String::new(),
            view_password: String::new(),
            view_out: None,
            volume: 1.0,
            muted: false,
            view_task: None,
            reply_input: String::new(),
            reply_msg: None,
            chat_input: String::new(),
            avatars: AvatarCache::default(),
            profile_open: false,
            nick_edit: crate::settings::nick_raw(),
            profile_msg: None,
            my_avatar: crate::avatar::load(),
            recent_avatars: (std::time::Instant::now() - Duration::from_secs(60), HashMap::new()),
            rec_files: (std::time::Instant::now() - Duration::from_secs(60), Vec::new()),
            thumbs: HashMap::new(),
            thumbs_checked: std::time::Instant::now() - Duration::from_secs(60),
            host_sub: 0,
            host_row: None,
            was_in_room: false,
            mon_thumb: Default::default(),
            mon_tex: None,
            view_sub: 0,
            host_chat_seen: None,
            view_chat_seen: None,
            startup: (!crate::updater::auto_update_disabled()).then(std::time::Instant::now),
            update_started: false,
            update_blocked: false,
            last_input: std::time::Instant::now(),
            saved_prefs: String::new(),
            prefs_changed: None,
            join_after_stop: None,
            cam_devices: Arc::new(std::sync::Mutex::new(None)),
            cam_sel: String::new(),
        };
        a.refresh();
        a.load_prefs();
        a.saved_prefs = a.prefs_json().to_string();
        crate::updater::check_in_background();
        a
    }

    fn refresh(&mut self) {
        self.monitors = sources::monitors();
        self.windows = sources::windows_for_picker();
        if self.sel_monitor >= self.monitors.len() {
            self.sel_monitor = 0;
        }
        self.out_devices = audio::output_devices();
        self.in_devices = audio::input_devices();
        self.audio_apps = crate::procaudio::audio_apps();
    }

    fn host_running(&self) -> bool {
        self.host_task.as_ref().is_some_and(|t| t.running())
    }

    fn view_running(&self) -> bool {
        self.view_task.as_ref().is_some_and(|t| t.running())
    }

    fn start_host(&mut self) {
        let source = match self.src_kind {
            SrcKind::Monitor => {
                let m = self.monitors.get(self.sel_monitor);
                self.live_desc = m.map(|m| m.label()).unwrap_or(crate::i18n::t("Monitor 1").into());
                Source::Monitor(m.map(|m| m.idx).unwrap_or(0))
            }
            SrcKind::Window => match self.sel_window.clone() {
                Some((mut hwnd, title)) => {
                    // A janela escolhida pode ter fechado (ex.: a janela da partida do LoL, que some
                    // quando o jogo acaba): procura outra com o mesmo nome; se não houver, explica.
                    if !sources::window_alive(hwnd) {
                        self.windows = sources::windows_for_picker();
                        match self.windows.iter().find(|w| w.title == title) {
                            Some(w) => {
                                hwnd = w.hwnd;
                                self.sel_window = Some((hwnd, title.clone()));
                            }
                            None => {
                                self.sel_window = None;
                                state::host(|h| {
                                    h.error = Some(crate::tr!(
                                        "A janela \"{title}\" fechou. Escolha de novo na lista. No LoL, escolha \"League of Legends\" (cliente do LoL) e deixe \"Seguir o jogo\" ligado: a partida entra sozinha na transmissão.",
                                        "The window \"{title}\" closed. Pick again from the list. For LoL, pick \"League of Legends\" (LoL client) and keep \"Follow the game\" on: the match joins the stream by itself."
                                    ))
                                });
                                return;
                            }
                        }
                    }
                    // Minimizada não dá para capturar: restaura sem roubar o foco.
                    if self.windows.iter().any(|w| w.hwnd == hwnd && w.minimized) || !sources::window_shown(hwnd) {
                        sources::restore_no_activate(hwnd);
                        std::thread::sleep(Duration::from_millis(300));
                    }
                    self.live_desc = crate::tr!("Janela: {title}", "Window: {title}");
                    Source::Window { hwnd, title }
                }
                None => {
                    state::host(|h| h.error = Some(crate::i18n::t("Selecione uma janela antes de iniciar a transmissão.").into()));
                    return;
                }
            },
        };
        let opts = host::HostOpts {
            port: net::DEFAULT_PORT,
            source,
            bitrate_mbps: self.bitrate,
            auto_bitrate: self.auto_bitrate,
            fps: self.fps,
            encoder: self.encoder.clone(),
            audio: self.audio,
            audio_device: self.audio_sel.clone(),
            mic: self.mic.clone(),
            password: (!self.password.is_empty()).then(|| self.password.clone()),
            upnp: self.upnp,
            room: true,
            approval: self.approval,
            ffmpeg: "ffmpeg".into(),
        };
        state::host(|h| *h = state::HostStatus::default());
        host::set_preview(self.preview);
        host::set_follow(self.follow_game);
        host::set_image(self.host_image);
        let (tx, rx) = oneshot::channel();
        let handle = self.rt.spawn(async move {
            let _ = host::run(opts, async {
                let _ = rx.await;
            })
            .await;
        });
        self.host_task = Some(Task { stop: Some(tx), handle });
    }

    fn start_view(&mut self) {
        *state::VIEW_CTL.lock().unwrap() =
            state::ViewCtl { volume: self.volume, muted: self.muted, ..Default::default() };
        audio::set_volume(self.volume);
        audio::set_muted(self.muted);
        let opts = viewer::ViewOpts {
            invite: self.invite.clone(),
            password: (!self.view_password.is_empty()).then(|| self.view_password.clone()),
            mpv: None,
            audio_device: self.view_out.clone(),
        };
        let (tx, rx) = oneshot::channel();
        let handle = self.rt.spawn(async move {
            let _ = viewer::run(opts, async {
                let _ = rx.await;
            })
            .await;
        });
        self.view_task = Some(Task { stop: Some(tx), handle });
    }

    // ---------- aba Transmitir ----------

    /// Linha de opção de Transmitir: uma aberta por vez. Devolve true enquanto estiver aberta.
    fn opt_row(&mut self, ui: &mut egui::Ui, n: u8, ic: &str, label: &str, value: &str) -> bool {
        if row(ui, ic, label, value, self.host_row == Some(n)) {
            self.host_row = if self.host_row == Some(n) { None } else { Some(n) };
        }
        self.host_row == Some(n)
    }

    /// Quadro no topo de Transmitir: uma miniatura do monitor escolhido (ou o nome da janela).
    fn source_preview(&mut self, ui: &mut egui::Ui) {
        // Menor quando a janela é baixa, para as opções caberem sem rolar.
        let height = (ui.clip_rect().height() * 0.27).clamp(90.0, 170.0);
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::click());
        ui.painter().rect_filled(rect, pal().radius, pal().input);
        let mut drawn = false;
        if self.src_kind == SrcKind::Monitor {
            if let Some(m) = self.monitors.get(self.sel_monitor).cloned() {
                // Uma foto a cada 3 s, só com esta janela em uso (não gasta nada durante o jogo).
                let mut slot = self.mon_thumb.lock().unwrap();
                if let Some((hmon, size, rgba)) = slot.img.take() {
                    let img = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
                    self.mon_tex = Some((hmon, ui.ctx().load_texture("monitor-thumb", img, egui::TextureOptions::LINEAR)));
                }
                let missing = !matches!(&self.mon_tex, Some((h, _)) if *h == m.hmon);
                let stale = slot.when.map_or(true, |t| t.elapsed() > Duration::from_secs(3));
                if !slot.busy && ((missing && slot.last != m.hmon) || (stale && ui.input(|i| i.focused))) {
                    slot.busy = true;
                    slot.last = m.hmon;
                    slot.when = Some(std::time::Instant::now());
                    let (out, ctx, m) = (self.mon_thumb.clone(), ui.ctx().clone(), m.clone());
                    std::thread::spawn(move || {
                        let shot = sources::monitor_thumb(&m, 640);
                        let mut slot = out.lock().unwrap();
                        slot.busy = false;
                        slot.img = shot.map(|(size, rgba)| (m.hmon, size, rgba));
                        ctx.request_repaint();
                    });
                }
                if let Some((_, tex)) = self.mon_tex.as_ref().filter(|(h, _)| *h == m.hmon) {
                    let s = tex.size_vec2();
                    let k = (rect.width() / s.x).min(rect.height() / s.y);
                    egui::Image::new(tex).rounding(pal().radius * 0.6).paint_at(ui, egui::Rect::from_center_size(rect.center(), s * k));
                    drawn = true;
                }
            }
        }
        if !drawn {
            let ic = if self.src_kind == SrcKind::Window { icon::APP_WINDOW } else { icon::MONITOR };
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, ic, egui::FontId::proportional(38.0), pal().muted);
        }
        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(crate::i18n::t("Trocar fonte:").trim_end_matches(':')).clicked() {
            self.host_row = Some(0);
        }
        ui.add_space(4.0);
        // As linhas de opção ficam coladas (o espaço já faz parte de cada uma).
        ui.spacing_mut().item_spacing.y = 0.0;
    }

    fn host_ui(&mut self, ui: &mut egui::Ui) {
        let st = state::HOST.lock().unwrap().clone();
        if self.host_running() {
            self.host_live_ui(ui, &st);
            return;
        }
        if let Some(e) = &st.error {
            error_box(ui, e);
        }
        self.source_preview(ui);

        // ---- O que transmitir ----
        let source = match self.src_kind {
            SrcKind::Monitor => self.monitors.get(self.sel_monitor).map(|m| m.label()).unwrap_or(crate::i18n::t("Monitor 1").into()),
            SrcKind::Window => self.sel_window.as_ref().map(|(_, t)| t.clone()).unwrap_or(crate::i18n::t("Selecione a janela...").into()),
        };
        if self.opt_row(ui, 0, icon::MONITOR, &crate::tr!("Tela", "Screen"), &source) {
            row_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.src_kind, SrcKind::Monitor, crate::i18n::t("\u{E32E}  Monitor"));
                    ui.selectable_value(&mut self.src_kind, SrcKind::Window, crate::i18n::t("\u{E26E}  Janela específica"))
                        .on_hover_text(crate::i18n::t("Captura nativa do Windows: a janela pode ser movida, redimensionada ou sobreposta sem interromper a transmissão. Evite minimizá-la."));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        quiet(ui);
                        if icon_button(ui, "\u{E094}", crate::i18n::t("Atualizar listas de monitores, janelas e áudio")).clicked() {
                            self.refresh();
                        }
                    });
                });
                match self.src_kind {
                    SrcKind::Monitor => {
                        egui::ComboBox::from_id_salt("monitor").width(ui.available_width()).selected_text(&source).show_ui(ui, |ui| {
                            for (i, m) in self.monitors.iter().enumerate() {
                                ui.selectable_value(&mut self.sel_monitor, i, m.label());
                            }
                        });
                    }
                    SrcKind::Window => {
                        // A lista se atualiza sozinha (janelas abrem e fecham, ex.: a partida do LoL).
                        if self.win_refreshed.elapsed() > Duration::from_secs(2) {
                            self.win_refreshed = std::time::Instant::now();
                            self.windows = sources::windows_for_picker();
                        }
                        let sel = self.sel_window.as_ref().map(|(_, t)| t.clone()).unwrap_or(crate::i18n::t("Selecione a janela...").into());
                        egui::ComboBox::from_id_salt("window").width(ui.available_width()).selected_text(sel).show_ui(ui, |ui| {
                            for w in &self.windows {
                                let label = if w.note.is_empty() { w.title.clone() } else { format!("{}   ({})", w.title, w.note) };
                                ui.selectable_value(&mut self.sel_window, Some((w.hwnd, w.title.clone())), label);
                            }
                        });
                        ui.checkbox(&mut self.follow_game, crate::i18n::t("\u{E26E} Seguir o jogo (cliente do LoL, Riot Client, Steam, Battle.net...)"))
                            .on_hover_text(crate::i18n::t("Transmitindo o launcher, quando ele abrir o jogo a transmissão passa sozinha para a janela do jogo, e volta para o launcher quando o jogo fechar. Coloque o jogo em tela cheia sem bordas ou em janela."));
                    }
                }
                ui.checkbox(&mut self.preview, crate::i18n::t("\u{E220}  Exibir pré-visualização da transmissão (sem áudio)"))
                    .on_hover_text(crate::i18n::t("Abre uma janela com a imagem exata recebida pelos espectadores. Se ela estiver no monitor transmitido, \
                     ocorre o efeito espelho; posicione a pré-visualização em outro monitor."));
            });
        }

        // Ajusta o padrão de áudio conforme a fonte: janela -> áudio do aplicativo; monitor -> sistema exceto Discord.
        if self.src_kind != self.last_src_kind {
            match (self.src_kind, &self.audio_sel) {
                (SrcKind::Window, AudioSel::AllExceptDiscord) => self.audio_sel = AudioSel::GameWindow,
                (SrcKind::Monitor, AudioSel::GameWindow) => self.audio_sel = AudioSel::AllExceptDiscord,
                _ => {}
            }
            self.last_src_kind = self.src_kind;
        }

        // ---- Som ----
        let sound = if !self.audio {
            crate::tr!("Sem som", "No sound")
        } else {
            let label = self.audio_sel.label();
            let label = label.trim_start_matches(|c: char| !c.is_alphanumeric());
            if self.mic.is_some() { crate::tr!("{label}, com microfone", "{label}, with microphone") } else { label.to_string() }
        };
        if self.opt_row(ui, 1, icon::SPEAKER_HIGH, &crate::tr!("Som", "Sound"), &sound) {
            row_body(ui, |ui| self.audio_options(ui));
        }

        // ---- Qualidade ----
        let quality = if self.auto_bitrate {
            crate::tr!("Automática até {} Mbps, {} FPS", "Automatic up to {} Mbps, {} FPS", self.bitrate, self.fps)
        } else {
            crate::tr!("Fixa em {} Mbps, {} FPS", "Fixed at {} Mbps, {} FPS", self.bitrate, self.fps)
        };
        if self.opt_row(ui, 2, icon::LIGHTNING, &crate::tr!("Qualidade", "Quality"), &quality) {
            row_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.auto_bitrate, true, crate::i18n::t("\u{E2DE} Automático"))
                        .on_hover_text(crate::i18n::t("Inicia em 70% do máximo, reduz automaticamente quando há perda de pacotes e volta a aumentar quando a conexão se estabiliza. O ajuste acompanha o espectador com a conexão mais lenta."));
                    ui.selectable_value(&mut self.auto_bitrate, false, crate::i18n::t("\u{E3E2} Fixo"))
                        .on_hover_text(crate::i18n::t("Bitrate constante. Espectadores com conexão insuficiente podem ter travamentos."));
                });
                let label = if self.auto_bitrate { crate::i18n::t("Mbps (máximo)") } else { crate::i18n::t("Mbps") };
                ui.add(egui::Slider::new(&mut self.bitrate, 3..=60).text(label));
                ui.horizontal(|ui| {
                    ui.label("FPS:");
                    for f in [30, 60, 120] {
                        ui.selectable_value(&mut self.fps, f, f.to_string());
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(crate::i18n::t("\u{E6C8} Imagem para quem assiste:"));
                    if let Some(img) = image_combo(ui, "img_setup", Some(self.host_image), false) {
                        self.host_image = img.unwrap_or_default();
                        host::set_image(self.host_image);
                    }
                });
                egui::CollapsingHeader::new(crate::i18n::t("Avançado")).id_salt("adv_quality").show(ui, |ui| {
                    self.speed_test_ui(ui);
                    ui.add_space(4.0);
                    ui.label(RichText::new(crate::i18n::t("Guia de bitrate")).strong());
                    bitrate_guide(ui, self.bitrate, &mut self.friends);
                });
            });
        }

        // ---- Acesso ----
        let access = match (self.approval, self.password.is_empty()) {
            (true, true) => crate::tr!("Com aprovação", "With approval"),
            (true, false) => crate::tr!("Com aprovação e senha", "With approval and password"),
            (false, true) => crate::tr!("Quem tiver o código entra", "Anyone with the code joins"),
            (false, false) => crate::tr!("Com senha", "With password"),
        };
        if self.opt_row(ui, 3, icon::LOCK_SIMPLE, &crate::tr!("Acesso", "Access"), &access) {
            row_body(ui, |ui| {
                ui.checkbox(&mut self.approval, crate::i18n::t("Sala de espera: aprovar cada espectador antes de exibir a transmissão"));
                let trusted = crate::settings::trusted_count();
                if self.approval && trusted > 0 {
                    ui.horizontal(|ui| {
                        hint(ui, &crate::tr!(
                            "{} espectador(es) que você já aprovou entram direto.",
                            "{} viewer(s) you approved before join directly.",
                            trusted
                        ));
                        if ui.small_button(crate::i18n::t("Esquecer todos")).on_hover_text(crate::i18n::t("Todos voltam a passar pela sala de espera")).clicked() {
                            crate::settings::clear_trusted();
                        }
                    });
                }
                ui.horizontal(|ui| {
                    ui.label(crate::i18n::t("Senha:"));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.password)
                            .password(true)
                            .desired_width(ui.available_width())
                            .hint_text(faded(crate::i18n::t("Recomendado"))),
                    );
                });
                egui::CollapsingHeader::new(crate::i18n::t("Avançado")).id_salt("adv_access").show(ui, |ui| {
                    ui.checkbox(&mut self.upnp, crate::i18n::t("Abrir porta automaticamente no roteador (UPnP)"));
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::t("Encoder:"));
                        egui::ComboBox::from_id_salt("enc").selected_text(&self.encoder).show_ui(ui, |ui| {
                            for e in ["auto", "amf", "nvenc", "qsv", "cpu"] {
                                ui.selectable_value(&mut self.encoder, e.to_string(), e);
                            }
                        });
                    });
                });
            });
        }

        // ---- Título (o que os amigos veem no aviso) ----
        let title = self.stream_title.trim();
        let title = if title.is_empty() { crate::tr!("O jogo que estiver na tela", "The game on screen") } else { title.to_string() };
        if self.opt_row(ui, 4, icon::MEGAPHONE, &crate::tr!("Título", "Title"), &title) {
            row_body(ui, |ui| title_field(ui, &mut self.stream_title, "title_setup"));
        }
    }

    /// Opções de som de Transmitir: a fonte e o microfone.
    fn audio_options(&mut self, ui: &mut egui::Ui) {
        ui.checkbox(&mut self.audio, crate::i18n::t("Transmitir áudio"));
        ui.add_enabled_ui(self.audio, |ui| {
            let window_mode = self.src_kind == SrcKind::Window;
            let help = match &self.audio_sel {
                AudioSel::GameWindow => crate::i18n::t("Somente o áudio do aplicativo transmitido. Discord, navegador e notificações não são incluídos."),
                AudioSel::AllExceptDiscord => crate::i18n::t("Todo o áudio do sistema, exceto o Discord. Evita que participantes de uma chamada de voz ouçam o próprio retorno."),
                AudioSel::App { .. } => crate::i18n::t("Somente o áudio deste aplicativo. Caso ele não esteja na lista, inicie-o e clique em \u{E094}."),
                AudioSel::DefaultOutput | AudioSel::Output(_) => "",
                AudioSel::Input(_) => crate::i18n::t("Captura um dispositivo de entrada de áudio."),
            };
            let combo = egui::ComboBox::from_id_salt("audio_src")
                .width(ui.available_width())
                .selected_text(self.audio_sel.label())
                .show_ui(ui, |ui| {
                    ui.add_enabled_ui(window_mode, |ui| {
                        ui.selectable_value(&mut self.audio_sel, AudioSel::GameWindow, AudioSel::GameWindow.label());
                    });
                    ui.selectable_value(&mut self.audio_sel, AudioSel::AllExceptDiscord, AudioSel::AllExceptDiscord.label());
                    if !self.audio_apps.is_empty() {
                        ui.separator();
                        ui.label(RichText::new(crate::i18n::t("Aplicativo específico (com áudio ativo)")).small().color(pal().muted));
                        for (pid, name) in &self.audio_apps {
                            let v = AudioSel::App { pid: *pid, name: name.clone() };
                            let l = v.label();
                            ui.selectable_value(&mut self.audio_sel, v, l);
                        }
                    }
                    ui.separator();
                    ui.label(RichText::new(crate::i18n::t("Dispositivo de saída (inclui o Discord)")).small().color(pal().muted));
                    ui.selectable_value(&mut self.audio_sel, AudioSel::DefaultOutput, AudioSel::DefaultOutput.label());
                    for d in &self.out_devices {
                        let v = AudioSel::Output(d.clone());
                        let l = v.label();
                        ui.selectable_value(&mut self.audio_sel, v, l);
                    }
                    ui.separator();
                    ui.label(RichText::new(crate::i18n::t("Dispositivos de entrada (mixagem estéreo, placa de captura)")).small().color(pal().muted));
                    for d in &self.in_devices {
                        let v = AudioSel::Input(d.clone());
                        let l = v.label();
                        ui.selectable_value(&mut self.audio_sel, v, l);
                    }
                })
                .response;
            if !help.is_empty() {
                combo.on_hover_text(help);
            }
            if matches!(self.audio_sel, AudioSel::DefaultOutput | AudioSel::Output(_)) {
                ui.label(
                    RichText::new(crate::i18n::t("\u{E4E0} Inclui o Discord: durante uma chamada de voz, os participantes ouvirão o retorno das próprias vozes."))
                        .small()
                        .color(warn_color()),
                );
            }

            let mut mic_on = self.mic.is_some();
            if ui
                .checkbox(&mut mic_on, crate::i18n::t("\u{E326} Incluir microfone"))
                .on_hover_text(crate::i18n::t("Desativado (recomendado durante chamadas de voz no Discord)."))
                .changed()
            {
                self.mic = if mic_on { audio::default_input().or_else(|| self.in_devices.first().cloned()) } else { None };
            }
            if let Some(cur) = self.mic.clone() {
                egui::ComboBox::from_id_salt("mic_dev").width(ui.available_width()).selected_text(&cur).show_ui(ui, |ui| {
                    for d in &self.in_devices {
                        ui.selectable_value(&mut self.mic, Some(d.clone()), d);
                    }
                });
                ui.label(
                    RichText::new(crate::i18n::t("\u{E4E0} Mantenha desativado durante chamadas no Discord: sua voz seria reproduzida em duplicidade (pela chamada e pela transmissão)."))
                        .small()
                        .color(warn_color()),
                );
            }
        });
    }

    fn host_live_ui(&mut self, ui: &mut egui::Ui, st: &state::HostStatus) {
        if st.invite.is_none() {
            card(ui, "", |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(crate::i18n::t("Preparando a transmissão...")).size(17.0).strong());
                });
                if let Some(p) = *crate::updater::FFMPEG_PROGRESS.lock().unwrap() {
                    ui.label(crate::i18n::t("Baixando o encoder de vídeo (FFmpeg, ~90 MB). Necessário apenas na primeira transmissão."));
                    ui.add(egui::ProgressBar::new(p).show_percentage().fill(pal().accent));
                } else {
                    hint(ui, crate::i18n::t("Detectando o encoder da placa de vídeo e inicializando a conexão."));
                }
            });
            return;
        }

        // ---- Cabeçalho: o essencial sempre à vista ----
        card(ui, "", |ui| {
            tall(ui);
            ui.horizontal(|ui| {
                pill(ui, crate::i18n::t("AO VIVO"), pal().live);
                // Trocar monitor/janela sem encerrar a transmissão.
                let mut chosen: Option<(Source, String)> = None;
                egui::ComboBox::from_id_salt("live_source")
                    .width(ui.available_width() - 44.0)
                    .selected_text(RichText::new(&self.live_desc).strong())
                    .show_ui(ui, |ui| {
                        for m in &self.monitors {
                            if ui.selectable_label(false, format!("\u{E32E}  {}", m.label())).clicked() {
                                chosen = Some((Source::Monitor(m.idx), m.label()));
                            }
                        }
                        ui.separator();
                        for w in &self.windows {
                            if ui.selectable_label(false, format!("\u{E26E}  {}", w.title)).clicked() {
                                chosen = Some((Source::Window { hwnd: w.hwnd, title: w.title.clone() }, crate::tr!("Janela: {}", "Window: {}", w.title)));
                            }
                        }
                    })
                    .response
                    .on_hover_text(crate::i18n::t("Trocar fonte:"));
                if ui.button("\u{E094}").on_hover_text(crate::i18n::t("Atualizar listas de monitores, janelas e áudio")).clicked() {
                    self.refresh();
                }
                if let Some((src, desc)) = chosen {
                    match host::switch_source(src) {
                        Ok(()) => self.live_desc = desc,
                        Err(e) => state::log(format!("{e:#}")),
                    }
                }
            });
            ui.add_space(4.0);
            // Números numa linha só (os detalhes aparecem ao passar o mouse; o gráfico fica em Ajustes).
            ui.label(
                RichText::new(crate::tr!(
                    "{} assistindo  ·  {:.1} Mbps",
                    "{} watching  ·  {:.1} Mbps",
                    st.viewers.len(),
                    st.mbps
                ))
                .color(pal().muted),
            )
            .on_hover_text(format!(
                "{}: {} Mbps\n{}: {:.1} Mbps\n{}: {:.0} Mbps",
                crate::i18n::t("Bitrate alvo"),
                st.bitrate,
                crate::i18n::t("Taxa de saída"),
                st.mbps,
                crate::i18n::t("Upload total"),
                st.mbps * st.viewers.len() as f64
            ));

            // Ações rápidas.
            ui.horizontal_wrapped(|ui| {
                if st.privacy {
                    if ui
                        .add(egui::Button::new(RichText::new(crate::i18n::t("\u{E3D0} Voltar a transmitir")).strong().color(on(pal().live))).fill(pal().live))
                        .on_hover_text(crate::i18n::t("Desliga o modo privacidade (Ctrl+F9)"))
                        .clicked()
                    {
                        host::set_privacy(false);
                    }
                }
                quiet(ui);
                ui.spacing_mut().button_padding.x = 8.0;
                if !st.privacy
                    && ui
                        .button(crate::tr!("\u{E224} Privacidade", "\u{E224} Privacy"))
                        .on_hover_text(crate::i18n::t("Os espectadores veem \"Volto já\" em vez da sua tela, sem som, até você voltar. Atalho: Ctrl+F9 (funciona dentro do jogo)."))
                        .clicked()
                {
                    host::set_privacy(true);
                }
                let rec_label = match &st.recording {
                    Some((t, _)) => {
                        let s = t.elapsed().as_secs();
                        RichText::new(crate::tr!("\u{E46E} Parar gravação ({:02}:{:02})", "\u{E46E} Stop recording ({:02}:{:02})", s / 60, s % 60)).color(pal().live)
                    }
                    None => RichText::new(crate::i18n::t("\u{E3EE} Gravar")),
                };
                if ui
                    .button(rec_label)
                    .on_hover_text(crate::i18n::t("Grava em MP4 exatamente o que os espectadores recebem, sem pesar mais na placa de vídeo. Arquivos em Vídeos\\GameStream."))
                    .clicked()
                {
                    host::toggle_record();
                }
                if ui
                    .add_enabled(crate::settings::replay(), egui::Button::new(crate::tr!("\u{E248} Replay", "\u{E248} Replay")))
                    .on_hover_text(crate::i18n::t("Salva os últimos 30 segundos da transmissão. Atalho: Ctrl+F10 (funciona dentro do jogo)."))
                    .clicked()
                {
                    host::save_replay();
                }
                if st.room.is_some() {
                    let left = st.called.filter(|(_, n, _)| *n >= 0).map(|(t, ..)| 240 - t.elapsed().as_secs() as i64).filter(|s| *s > 0);
                    let label = match left {
                        Some(s) => crate::tr!("\u{E324} Chamar amigos ({}:{:02})", "\u{E324} Call friends ({}:{:02})", s / 60, s % 60),
                        None => crate::tr!("\u{E324} Chamar amigos", "\u{E324} Call friends"),
                    };
                    if ui
                        .add_enabled(st.room_online && left.is_none(), egui::Button::new(label))
                        .on_hover_text(crate::tr!(
                            "Mostra um aviso \"está te chamando\" para quem já te assistiu e está com o GameStream aberto agora (no máximo a cada 4 minutos).",
                            "Shows an \"is calling you\" popup to people who have watched you and have GameStream open now (at most every 4 minutes)."
                        ))
                        .clicked()
                    {
                        crate::room::call_friends();
                    }
                }
                let (label, tip) = if st.preview_open {
                    (crate::tr!("\u{E224} Prévia", "\u{E224} Preview"), crate::i18n::t("\u{E224}  Ocultar pré-visualização"))
                } else {
                    (crate::tr!("\u{E220} Prévia", "\u{E220} Preview"), crate::i18n::t("\u{E220}  Exibir pré-visualização"))
                };
                if ui.button(label).on_hover_text(tip).clicked() {
                    self.preview = !st.preview_open;
                    host::set_preview(self.preview);
                }
            });

            // Código da sala (para mandar aos amigos), sempre à mão.
            if let Some(room) = &st.room {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(crate::i18n::t("Código da sala")).small().color(pal().muted));
                    ui.label(RichText::new(room).size(17.0).monospace());
                    if ui.small_button("\u{E1CA}").on_hover_text(crate::i18n::t("Copiar código da sala")).clicked() {
                        ui.output_mut(|o| o.copied_text = room.clone());
                    }
                    if let Some(link) = crate::room::parse_code(room).and_then(|c| crate::link::web_link(&c)) {
                        if ui
                            .small_button(crate::i18n::t("\u{E2E2} Copiar link"))
                            .on_hover_text(crate::tr!(
                                "Quem clicar no link entra direto na sala (com o GameStream instalado):\n{link}",
                                "Whoever clicks the link joins the room directly (with GameStream installed):\n{link}"
                            ))
                            .clicked()
                        {
                            ui.output_mut(|o| o.copied_text = link.clone());
                            state::log(crate::tr!("Link copiado: {link}", "Link copied: {link}"));
                        }
                    }
                    let (txt, col) = if st.room_online { (crate::i18n::t("online"), pal().ok) } else { (crate::i18n::t("conectando ao servidor..."), warn_color()) };
                    ui.label(RichText::new(txt).small().color(col));
                });
            }

            // Avisos que pedem atenção (com atalho para a aba certa).
            let warn = warn_color();
            if st.privacy {
                ui.label(RichText::new(crate::i18n::t("\u{E224} Modo privacidade ligado: os espectadores veem \"Volto já\" (sem imagem e sem som).")).strong().color(pal().live));
            }
            if let Some(t) = &st.source_lost {
                ui.add(
                    egui::Label::new(
                        RichText::new(crate::tr!(
                            "\u{E4E0} A janela \"{t}\" fechou. A transmissão volta sozinha quando ela abrir de novo; ou escolha outra fonte na lista acima.",
                            "\u{E4E0} The window \"{t}\" closed. The stream comes back by itself when it opens again; or pick another source in the list above."
                        ))
                        .strong()
                        .color(warn),
                    )
                    .wrap(),
                );
            }
            if st.recording.is_some() {
                dot_label(ui, RichText::new(crate::i18n::t("Gravando")).small(), pal().live);
            }
            if !st.pending.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(crate::tr!("\u{E2B2} {} pessoa(s) na sala de espera", "\u{E2B2} {} person(s) in the waiting room", st.pending.len())).strong().color(warn));
                    if self.host_sub != 0 && ui.small_button(crate::tr!("Ver", "View")).clicked() {
                        self.host_sub = 0;
                    }
                });
            }
            if st.reach_level > 0 || st.blocked_tries > 0 {
                ui.horizontal(|ui| {
                    let text = match st.reach_level {
                        1 => crate::tr!("\u{E4E0} Só quem tem IPv6 consegue te assistir agora.", "\u{E4E0} Only people with IPv6 can watch you right now."),
                        2 => crate::tr!("\u{E4E0} Só quem está na mesma VPN consegue te assistir.", "\u{E4E0} Only people on the same VPN can watch you."),
                        3 => crate::tr!("\u{E4E0} Só quem está na sua rede local consegue te assistir.", "\u{E4E0} Only people on your local network can watch you."),
                        _ => crate::tr!("\u{E4E0} Alguém tentou entrar e não conseguiu.", "\u{E4E0} Someone tried to join and couldn't."),
                    };
                    ui.label(RichText::new(text).color(warn));
                    if self.host_sub != 2 && ui.small_button(crate::tr!("Como resolver", "How to fix")).clicked() {
                        self.host_sub = 2;
                    }
                });
            }
            if let Some(f) = &st.follow {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(f).small().color(pal().muted));
                    if ui.small_button(crate::i18n::t("Desligar")).on_hover_text(crate::i18n::t("Para de trocar sozinho entre o launcher e o jogo")).clicked() {
                        self.follow_game = false;
                        host::set_follow(false);
                    }
                });
            } else if self.src_kind == SrcKind::Window && !self.follow_game {
                if ui.small_button(crate::i18n::t("\u{E26E} Seguir o jogo")).on_hover_text(crate::i18n::t("Quando o launcher abrir o jogo, a transmissão troca sozinha (e volta quando o jogo fechar)")).clicked() {
                    self.follow_game = true;
                    host::set_follow(true);
                }
            }
            if st.paused {
                ui.label(
                    RichText::new(crate::i18n::t("\u{E39E} Ninguém assistindo: a codificação está pausada para poupar a placa de vídeo. Volta sozinha quando alguém entrar."))
                        .small()
                        .color(pal().muted),
                );
            }
        });

        // ---- Abas: espectadores, chat, convite e ajustes ----
        let unread = unread_chat(&st.chat, "h", &self.host_chat_seen);
        let waiting = st.pending.len();
        let hs = self.host_sub;
        sub_tabs(
            ui,
            &mut self.host_sub,
            &[
                (crate::tr!("Espectadores ({})", "Viewers ({})", st.viewers.len()), waiting),
                ("Chat".to_string(), if hs == 1 { 0 } else { unread }),
                (crate::tr!("Convite", "Invite"), 0),
                (crate::tr!("Ajustes", "Settings"), 0),
            ],
        );
        if self.host_sub == 1 {
            self.host_chat_seen = chat_tail(&st.chat);
        }

        match self.host_sub {
            0 => self.host_viewers_tab(ui, st),
            1 => {
                card(ui, "", |ui| {
                    if let Some(msg) = chat_box(ui, &mut self.avatars, "h", &st.chat, &st.avatars, &mut self.chat_input) {
                        match msg.strip_prefix("react:") {
                            Some(r) => host::send_react(r),
                            None => host::send_chat(&msg),
                        }
                    }
                });
            }
            2 => self.host_invite_tab(ui, st),
            _ => self.host_settings_tab(ui, st),
        }
    }

    /// Aba "Espectadores": sala de espera e quem está assistindo.
    fn host_viewers_tab(&mut self, ui: &mut egui::Ui, st: &state::HostStatus) {
        if !st.pending.is_empty() {
            card(ui, crate::i18n::t("Sala de espera"), |ui| {
                for (id, who) in &st.pending {
                    ui.horizontal(|ui| {
                        ui.label(format!("\u{E2B2}  {who}"));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button(crate::i18n::t("Recusar")).clicked() {
                                host::decide(*id, false);
                            }
                            if ui
                                .add(egui::Button::new(RichText::new(crate::i18n::t("Aprovar")).strong().color(on(pal().ok))).fill(pal().ok))
                                .on_hover_text(crate::i18n::t("Fica lembrado: nas próximas transmissões, esta pessoa entra direto"))
                                .clicked()
                            {
                                host::decide(*id, true);
                            }
                        });
                    });
                }
            });
        }

        let avatars = &mut self.avatars;
        card(ui, "", |ui| {
            if st.preview_open {
                ui.label(RichText::new(crate::i18n::t("\u{E32E}  Pré-visualização local (sem áudio)")).color(pal().muted));
            }
            if st.low_active {
                ui.label(
                    RichText::new(crate::tr!(
                        "\u{E9C0} Versão leve ativa (720p, 30 FPS, {} Mbps) para quem tem a conexão mais fraca",
                        "\u{E9C0} Light version active (720p, 30 FPS, {} Mbps) for weaker connections",
                        st.low_bitrate
                    ))
                    .small()
                    .color(pal().muted),
                );
            }
            if st.viewers.is_empty() {
                hint(ui, &crate::tr!(
                    "Ninguém assistindo ainda. Mande o código da sala (acima) para os amigos ou use \"Chamar amigos\".",
                    "Nobody watching yet. Send the room code (above) to your friends or use \"Call friends\"."
                ));
            }
            let warn = warn_color();
            for (i, v) in st.viewers.iter().enumerate() {
                if i > 0 {
                    ui.separator();
                }
                ui.horizontal(|ui| {
                    let tex = avatars.get(ui.ctx(), &format!("h:{}", v.id), st.avatars.get(&v.id));
                    avatar_circle(ui, tex.as_ref(), &v.name, 34.0);
                    ui.label(RichText::new(&v.name).font(semibold(14.5))).on_hover_text(format!(
                        "{}\nping {} ms  ·  {}  ·  {:.1} Mbps{}",
                        v.ip,
                        v.ping_ms,
                        crate::tr!("perda {:.1}%", "loss {:.1}%", v.loss),
                        v.mbps,
                        if v.version.is_empty() { String::new() } else { format!("\nv{}", v.version) }
                    ));
                    ui.label(RichText::new(format!("{} ms", v.ping_ms)).small().color(pal().muted));
                    if v.loss >= 2.0 {
                        ui.label(RichText::new(crate::tr!("perda {:.1}%", "loss {:.1}%", v.loss)).small().color(warn));
                    }
                    if v.low {
                        ui.label(RichText::new(crate::i18n::t("\u{E9C0} versão leve")).small().color(warn)).on_hover_text(crate::i18n::t(
                            "A conexão dele está mais fraca que a dos outros: ele recebe uma versão mais leve (720p, 30 FPS) e os outros continuam na qualidade normal. Volta sozinho quando a conexão melhorar.",
                        ));
                    }
                    if v.version.is_empty() {
                        ui.label(RichText::new(crate::i18n::t("versão antiga")).small().color(warn))
                            .on_hover_text(crate::i18n::t("Sem chat e lista da sala. Peça para ele abrir o GameStream de novo para atualizar."));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        quiet(ui);
                        if ui
                            .small_button(RichText::new(crate::i18n::t("Remover")).color(pal().muted))
                            .on_hover_text(crate::i18n::t("Desconecta, bloqueia até o fim da transmissão e esquece a aprovação (volta a passar pela sala de espera)"))
                            .clicked()
                        {
                            host::kick(&v.key);
                        }
                    });
                });
            }
        });
    }

    /// Aba "Convite": como as pessoas entram, o que os amigos veem e quem consegue assistir.
    fn host_invite_tab(&mut self, ui: &mut egui::Ui, st: &state::HostStatus) {
        if st.room.is_some() {
            let title = &mut self.stream_title;
            card(ui, &crate::tr!("\u{E324} Amigos", "\u{E324} Friends"), |ui| {
                let nick = crate::settings::nick();
                let seen = match &st.activity {
                    Some(a) if a.kind == "game" => crate::tr!("{} está jogando {}", "{} is playing {}", nick, a.text),
                    Some(a) => crate::tr!("{} está ao vivo: \"{}\"", "{} is live: \"{}\"", nick, a.text),
                    None => crate::tr!("{} está ao vivo", "{} is live", nick),
                };
                ui.label(RichText::new(crate::tr!("Quem já te assistiu vê: {}", "People who watched you see: {}", seen)).color(pal().muted));
                title_field(ui, title, "title_live");
                match st.called {
                    Some((t, n, _)) if n >= 0 && t.elapsed() < Duration::from_secs(600) => {
                        let txt = if n == 0 {
                            crate::tr!("Último chamado: ninguém com o GameStream aberto.", "Last call: nobody had GameStream open.")
                        } else {
                            crate::tr!("Último chamado: enviado para {} amigo(s).", "Last call: sent to {} friend(s).", n)
                        };
                        hint(ui, &txt);
                    }
                    _ => {}
                }
            });
        }

        card_help(ui, crate::i18n::t("Convite"), crate::i18n::t("Espectadores podem digitar o código da sala ou colar o convite completo; a conexão é liberada automaticamente."), |ui| {
            // O convite completo (GS-...) só é necessário sem o servidor de salas: com ele no ar,
            // o código da sala e o link já entregam esse convite automaticamente.
            if !st.room_online {
                if st.room.is_some() {
                    hint(ui, crate::i18n::t("Sem o servidor de salas no momento: envie o convite completo."));
                }
                if ui
                    .add(egui::Button::new(RichText::new(crate::i18n::t("\u{E1CA}  Copiar convite")).strong().color(on(pal().accent))).fill(pal().accent))
                    .clicked()
                {
                    if let Some(code) = &st.invite {
                        ui.output_mut(|o| o.copied_text = code.clone());
                        state::log(crate::i18n::t("Convite copiado."));
                    }
                }
            }
            ui.label(crate::tr!("\u{E2FA} Código de segurança: {}", "\u{E2FA} Security code: {}", st.security_code))
                .on_hover_text(crate::i18n::t("Os espectadores verão este mesmo código. Um código diferente indica interceptação da conexão."));
            egui::CollapsingHeader::new(crate::i18n::t("Endereços de conexão")).show(ui, |ui| {
                for r in &st.reach {
                    hint(ui, r);
                }
                if st.room_online
                    && ui
                        .small_button(crate::i18n::t("\u{E1CA} Copiar convite completo"))
                        .on_hover_text(crate::i18n::t("Só é necessário se o servidor de salas sair do ar: quem colar o convite completo entra sem ele."))
                        .clicked()
                {
                    if let Some(code) = &st.invite {
                        ui.output_mut(|o| o.copied_text = code.clone());
                        state::log(crate::i18n::t("Convite copiado."));
                    }
                }
            });
        });

        // Quem consegue assistir: avisa quando só quem tem IPv6 (ou VPN/rede local) consegue entrar.
        if st.reach_level > 0 || st.blocked_tries > 0 {
            card(ui, crate::i18n::t("\u{E0F2} Quem consegue te assistir"), |ui| {
                let warn = warn_color();
                let text = match st.reach_level {
                    1 => crate::i18n::t("\u{E4E0} Só quem tem IPv6 consegue te assistir agora. Amigos sem IPv6 ficam em \"tempo de conexão esgotado\"."),
                    2 => crate::i18n::t("\u{E4E0} Só quem está na mesma VPN (Tailscale) consegue te assistir."),
                    3 => crate::i18n::t("\u{E4E0} Só quem está na sua rede local consegue te assistir."),
                    _ => crate::i18n::t("Todos conseguem te assistir."),
                };
                ui.label(RichText::new(text).strong().color(warn));
                if st.blocked_tries > 0 {
                    ui.label(RichText::new(crate::tr!(
                        "{} tentativa(s) de entrar sem caminho até você (a internet da pessoa não tem IPv6).",
                        "{} attempt(s) to join with no path to you (their internet has no IPv6).",
                        st.blocked_tries
                    ))
                    .color(warn));
                }
                if st.cgnat {
                    hint(ui, crate::i18n::t("Sua operadora usa CGNAT (IPv4 compartilhado): abrir porta não resolve. Peça um IPv4 público à operadora, ou usem IPv6 ou o Tailscale."));
                } else {
                    ui.label(RichText::new(crate::i18n::t("Para liberar para todos (ligar o UPnP no modem):")).strong());
                    let gw = st.gateway.clone().unwrap_or_else(|| "192.168.0.1".into());
                    hint(ui, &crate::tr!(
                        "1. Abra http://{gw} no navegador e entre com o usuário e a senha da etiqueta do modem.\n2. Procure \"UPnP\" (em Rede, Avançado ou NAT) e ative.\n3. Pare e comece a transmissão de novo: o GameStream abre a porta sozinho.\nSem UPnP no modem: crie um redirecionamento da porta UDP 9000 para este PC.",
                        "1. Open http://{gw} in the browser and sign in with the username and password on the router's label.\n2. Look for \"UPnP\" (under Network, Advanced or NAT) and turn it on.\n3. Stop and start the stream again: GameStream opens the port by itself.\nNo UPnP on the router: forward UDP port 9000 to this PC."
                    ));
                    if ui.button(crate::tr!("\u{E288} Abrir a página do modem ({gw})", "\u{E288} Open the router page ({gw})")).clicked() {
                        let _ = std::process::Command::new("explorer").arg(format!("http://{gw}")).spawn();
                    }
                }
                hint(ui, crate::i18n::t("Outras saídas: o amigo ativa o IPv6 no modem ou pede para a operadora (ele confere em test-ipv6.com), ou vocês dois usam o Tailscale (gratuito)."));
            });
        }

        // Com o servidor de salas no ar a liberação é automática; o código de resposta (GS-R-...)
        // só existe para quem entrou colando o convite completo.
        if !st.room_online {
            card(ui, crate::i18n::t("Liberar espectador"), |ui| {
                hint(
                    ui,
                    crate::i18n::t("Se um espectador não conseguir conectar, ele receberá um código de resposta (GS-R-...). Cole o código aqui para liberar a conexão através do firewall do seu roteador."),
                );
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.reply_input).hint_text(faded("GS-R-...")).desired_width(ui.available_width() - 90.0));
                    if ui.add_enabled(!self.reply_input.trim().is_empty(), egui::Button::new(crate::i18n::t("Liberar"))).clicked() {
                        self.reply_msg = Some(match host::release_viewer(&self.reply_input) {
                            Ok(_) => {
                                self.reply_input.clear();
                                (true, crate::i18n::t("Liberação enviada. O espectador deve conectar em alguns segundos.").into())
                            }
                            Err(e) => (false, format!("{e:#}")),
                        });
                    }
                });
                if let Some((ok, msg)) = &self.reply_msg {
                    let col = if *ok { pal().ok } else { warn_color() };
                    ui.label(RichText::new(msg).small().color(col));
                }
            });
        }
    }

    /// Aba "Ajustes" da transmissão: replay e pasta, imagem, câmera e o gráfico.
    fn host_settings_tab(&mut self, ui: &mut egui::Ui, st: &state::HostStatus) {
        card_help(ui, crate::i18n::t("\u{E8C2} Privacidade, gravação e replay"), crate::i18n::t("Atalhos durante o jogo: Ctrl+F9 = modo privacidade · Ctrl+F10 = salvar replay."), |ui| {
            ui.horizontal(|ui| {
                let mut replay_on = crate::settings::replay();
                if ui
                    .checkbox(&mut replay_on, crate::i18n::t("Replay instantâneo"))
                    .on_hover_text(crate::i18n::t("Guarda sempre os últimos 30 segundos na memória (cerca de 80 MB a 20 Mbps) para salvar uma jogada na hora."))
                    .changed()
                {
                    crate::settings::set_replay(replay_on);
                }
                if replay_on && st.replay_secs > 0 {
                    hint(ui, &crate::tr!("{} s guardados", "{} s stored", st.replay_secs));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button(crate::i18n::t("\u{E24A} Trocar pasta")).on_hover_text(crate::i18n::t("Escolhe onde salvar as gravações e os replays")).clicked() {
                        let pick = rfd::FileDialog::new()
                            .set_title(crate::i18n::t("Onde salvar as gravações e os replays"))
                            .set_directory(crate::record::display_dir())
                            .pick_folder();
                        if let Some(d) = pick {
                            let d = d.display().to_string();
                            state::log(crate::tr!("[gravação] vídeos serão salvos em {d}", "[recording] videos will be saved to {d}"));
                            crate::settings::set_videos_dir(Some(d));
                        }
                    }
                    if ui.small_button(crate::i18n::t("\u{E256} Abrir pasta")).clicked() {
                        let dir = crate::record::videos_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        let target = st.last_saved.clone().filter(|p| std::path::Path::new(p).exists());
                        let _ = match target {
                            Some(p) => std::process::Command::new("explorer").arg(format!("/select,{p}")).spawn(),
                            None => std::process::Command::new("explorer").arg(&dir).spawn(),
                        };
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new(crate::tr!("Salvando em: {}", "Saving to: {}", crate::record::display_dir().display())).small().color(pal().muted)).wrap());
                if crate::settings::videos_dir().is_some()
                    && ui.small_button(crate::i18n::t("Usar a pasta padrão")).on_hover_text(crate::i18n::t("Volta a salvar em Vídeos\\GameStream")).clicked()
                {
                    crate::settings::set_videos_dir(None);
                }
            });
        });
        card_help(ui, crate::i18n::t("\u{E6C8} Imagem para quem assiste"), crate::i18n::t("Como o controle de imagem de uma TV: o ajuste é aplicado no player de quem assiste (na placa de vídeo dele), então não pesa na transmissão nem perde qualidade. Cada espectador pode trocar só para ele. A gravação fica sem o ajuste."), |ui| {
            if let Some(img) = image_combo(ui, "img_host", Some(self.host_image), false) {
                self.host_image = img.unwrap_or_default();
                host::set_image(self.host_image);
            }
            if let Some(img) = image_sliders(ui, self.host_image) {
                self.host_image = img;
                host::set_image(img);
            }
        });
        self.cam_card(ui, true, st.cam_on, st.cam_error.clone());
        card(ui, crate::tr!("\u{E154} Transmissão", "\u{E154} Stream").as_str(), |ui| {
            let out: Vec<f32> = st.history.iter().map(|s| s.mbps).collect();
            let target: Vec<f32> = st.history.iter().map(|s| s.fps).collect();
            line_chart(ui, crate::i18n::t("Taxa de saída (linha tracejada: bitrate alvo)"), "Mbps", &out, pal().ok, Some((&target, pal().muted)));
            hint(ui, &format!("Encoder: {}", st.encoder));
        });
    }

    // ---------- aba Assistir ----------

    fn view_ui(&mut self, ui: &mut egui::Ui) {
        let vs = state::VIEW.lock().unwrap().clone();
        let running = self.view_running();

        if running && vs.phase == ViewPhase::Connected {
            self.view_live_ui(ui, &vs);
            return;
        }

        if vs.phase == ViewPhase::Error && !running {
            error_box(ui, &vs.text);
        }
        if !running {
            if vs.phase == ViewPhase::Idle {
                if let Some(n) = &vs.notice {
                    card(ui, "", |ui| {
                        ui.label(RichText::new(n).size(16.0).strong());
                    });
                }
            }
            if let Some(code) = self.friends_card(ui) {
                // Mesmo caminho do link de convite (troca de sala se já estiver assistindo).
                *crate::link::PENDING.lock().unwrap() = Some(code);
            }
            let title = crate::tr!("Entrar com um código", "Join with a code");
            card(ui, &title, |ui| {
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.invite)
                            .margin(egui::Margin::symmetric(10.0, 8.0))
                            .desired_width(ui.available_width() - 130.0)
                            .hint_text(faded(&crate::tr!("Código da sala (KX7-92B) ou convite", "Room code (KX7-92B) or invite"))),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let ready = !self.invite.trim().is_empty();
                    let mut b = egui::Button::new(RichText::new(crate::tr!("Entrar", "Join")).font(semibold(14.5)).color(if ready { pal().on_accent } else { pal().muted }))
                        .min_size(egui::vec2(100.0, 35.0));
                    if ready {
                        b = b.fill(pal().accent);
                    }
                    if (ui.add_enabled(ready, b).clicked() || enter) && ready {
                        self.start_view();
                    }
                });
                egui::CollapsingHeader::new(crate::tr!("Senha e saída de som", "Password and sound output")).id_salt("view_opts").show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::t("Senha:"));
                        ui.add(egui::TextEdit::singleline(&mut self.view_password).password(true).desired_width(ui.available_width()));
                    });
                    ui.label(crate::i18n::t("Saída de áudio:"));
                    let sel = self.view_out.clone().unwrap_or(crate::i18n::t("Padrão do Windows").into());
                    egui::ComboBox::from_id_salt("view_out").width(ui.available_width()).selected_text(sel).show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.view_out, None, crate::i18n::t("Padrão do Windows"));
                        for d in &self.out_devices {
                            ui.selectable_value(&mut self.view_out, Some(d.clone()), format!("\u{E44A} {d}"));
                        }
                    });
                });
            });
        } else {
            card(ui, "", |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let title = if vs.reconnecting.is_some() { crate::i18n::t("Reconectando...") } else { crate::i18n::t("Conectando...") };
                    ui.label(RichText::new(title).size(17.0).strong());
                });
                if let Some(r) = &vs.reconnecting {
                    ui.label(RichText::new(r).color(pal().muted));
                    hint(ui, crate::i18n::t("A janela do vídeo continua aberta e volta sozinha quando a conexão voltar (até 3 minutos)."));
                }
                if !vs.text.is_empty() && vs.text != crate::i18n::t("Conectando...") && vs.reply_code.is_none() {
                    ui.label(RichText::new(&vs.text).color(pal().muted));
                }
                if let Some(code) = &vs.reply_code {
                    ui.add_space(6.0);
                    ui.label(RichText::new(crate::i18n::t("A conexão direta não respondeu.")).strong());
                    ui.label(
                        crate::i18n::t("Envie o código de resposta abaixo ao transmissor. Ele deve colá-lo em \"Liberar espectador\"; a conexão será concluída automaticamente."),
                    );
                    egui::Frame::none()
                        .fill(pal().input)
                        .rounding(pal().radius * 0.8)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(code).monospace().small().color(pal().muted)).wrap());
                        });
                    if ui
                        .add(egui::Button::new(RichText::new(crate::i18n::t("\u{E1CA}  Copiar código de resposta")).strong().color(on(pal().accent))).fill(pal().accent))
                        .clicked()
                    {
                        ui.output_mut(|o| o.copied_text = code.clone());
                    }
                    hint(ui, crate::i18n::t("Aguardando por até 3 minutos."));
                }
            });
        }
    }

    fn view_live_ui(&mut self, ui: &mut egui::Ui, vs: &state::ViewStatus) {
        // Volume e janela: a mesma informação do painel dentro da janela do vídeo (sincronizado nos dois sentidos).
        let mut ctl = state::VIEW_CTL.lock().unwrap().clone();

        // ---- Cabeçalho: com quem, a conexão em uma linha e os controles do vídeo ----
        card(ui, "", |ui| {
            let s = &vs.stats;
            let warn = warn_color();
            ui.horizontal(|ui| {
                let name = if vs.host_name.is_empty() { vs.peer.clone() } else { vs.host_name.clone() };
                let png = vs.roster.iter().find(|m| m.host).and_then(|m| vs.avatars.get(&m.id));
                let tex = self.avatars.get(ui.ctx(), "v:host", png);
                avatar_circle(ui, tex.as_ref(), &name, 42.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(&name).font(semibold(17.0)));
                    // O jogo (ou o título) que o transmissor está mostrando.
                    let playing = crate::room::parse_code(&self.invite).and_then(|c| crate::notify::rooms().get(&c).and_then(|i| i.activity.clone()));
                    let playing = playing.map_or_else(|| crate::tr!("Ao vivo", "Live"), |a| a.text);
                    ui.label(RichText::new(playing).small().color(pal().muted));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (col, extra) = if s.loss >= 2.0 {
                        (warn, crate::tr!("  ·  perda {:.1}%", "  ·  loss {:.1}%", s.loss))
                    } else {
                        (pal().ok, String::new())
                    };
                    let safe = if vs.verified {
                        crate::tr!(
                            "Conexão criptografada · identidade do transmissor verificada · código {}",
                            "Encrypted connection · streamer identity verified · code {}",
                            vs.code
                        )
                    } else {
                        crate::tr!(
                            "Conexão criptografada, porém a identidade do transmissor não foi verificada (conexão por IP) · código {}",
                            "Encrypted connection, but the streamer's identity was not verified (IP connection) · code {}",
                            vs.code
                        )
                    };
                    ui.label(RichText::new(format!("{} ms  ·  {} FPS{extra}", s.ping_ms, s.fps)).small().color(col)).on_hover_text(format!(
                        "{}: {:.1}%\n{}: {:.1} Mbps\n{}\n\n{safe}",
                        crate::i18n::t("Perda de pacotes"),
                        s.loss,
                        crate::i18n::t("Taxa recebida"),
                        s.mbps,
                        vs.peer
                    ));
                    if !vs.verified {
                        ui.label(RichText::new("\u{E4E0}").color(warn)).on_hover_text(safe);
                    }
                });
            });
            ui.add_space(6.0);
            // Som e janela do vídeo.
            tall(ui);
            ui.horizontal(|ui| {
                quiet(ui);
                let (ic, tip) = if ctl.muted { ("\u{E458}", crate::i18n::t("Ativar som")) } else { ("\u{E450}", crate::i18n::t("Silenciar")) };
                if icon_button(ui, ic, tip).clicked() {
                    ctl.muted = !ctl.muted;
                }
                let mut pct = ctl.volume * 100.0;
                ui.spacing_mut().slider_width = (ui.available_width() - 210.0).max(100.0);
                if ui.add_enabled(!ctl.muted, egui::Slider::new(&mut pct, 0.0..=200.0).fixed_decimals(0).suffix("%")).changed() {
                    ctl.volume = pct / 100.0;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.menu_button(RichText::new(icon::DOTS_THREE).size(21.0), |ui| {
                        ui.set_min_width(210.0);
                        if ui.button(crate::tr!("\u{E434} Ajustes", "\u{E434} Settings")).clicked() {
                            self.view_sub = 2;
                            ui.close_menu();
                        }
                        if ui.button(crate::tr!("\u{E000} Conexão", "\u{E000} Connection")).clicked() {
                            self.view_sub = 3;
                            ui.close_menu();
                        }
                        ui.checkbox(&mut ctl.on_top, crate::i18n::t("Manter sobre as demais janelas"));
                    })
                    .response
                    .named(&crate::tr!("Mais opções", "More options"));
                    if icon_button(ui, icon::CORNERS_OUT, &crate::tr!("Tela cheia", "Fullscreen")).clicked() {
                        ctl.fullscreen_toggles += 1;
                    }
                    ui.add_enabled_ui(crate::settings::replay(), |ui| {
                        if icon_button(ui, icon::SCISSORS, &crate::tr!(
                            "Salvar clipe: guarda em vídeo os últimos 30 segundos do que você está assistindo, com som. Vai para Gravações. Atalho: Ctrl+F10 (funciona com o vídeo em tela cheia).",
                            "Save clip: keeps the last 30 seconds of what you're watching as a video, with sound. It goes to Recordings. Shortcut: Ctrl+F10 (works with the video in fullscreen)."
                        ))
                        .on_disabled_hover_text(crate::tr!("Ligue \"Guardar os últimos 30 segundos\" em Ajustes.", "Turn on \"Keep the last 30 seconds\" in Settings."))
                        .clicked()
                        {
                            crate::clip::save();
                        }
                    });
                });
            });
            if vs.privacy {
                ui.label(RichText::new(crate::i18n::t("\u{E39E} O transmissor pausou a imagem por um instante (modo privacidade). Volta já.")).strong().color(warn));
            }
            if vs.low {
                ui.label(RichText::new(crate::i18n::t("\u{E9C0} Sua conexão está mais fraca que a dos outros: você recebe a versão leve (720p, 30 FPS) para não travar. Volta à qualidade normal sozinho.")).small().color(pal().muted));
            }
            if s.loss >= 2.0 {
                hint(ui, crate::i18n::t("Perda de pacotes elevada: a conexão (ou o Wi-Fi) está instável. Com bitrate automático, o transmissor reduzirá a taxa."));
            }
            if vs.host_version.as_deref() == Some("") {
                ui.label(RichText::new(crate::i18n::t("\u{E4E0} O transmissor está numa versão antiga do GameStream")).strong().color(warn))
                    .on_hover_text(crate::i18n::t("O vídeo e o som funcionam, mas o chat e a lista da sala só aparecem quando os dois estiverem na versão nova. Peça para ele fechar e abrir o GameStream: a atualização é automática."));
            }
        });

        // ---- Chat e Sala em abas; Ajustes e Conexão abrem pelo menu "⋯" ----
        let unread = unread_chat(&vs.chat, &vs.my_id, &self.view_chat_seen);
        if self.view_sub < 2 {
            let vsub = self.view_sub;
            sub_tabs(
                ui,
                &mut self.view_sub,
                &[
                    ("Chat".to_string(), if vsub == 0 { 0 } else { unread }),
                    (crate::tr!("Sala ({})", "Room ({})", vs.roster.len()), 0),
                ],
            );
        } else {
            ui.horizontal(|ui| {
                let title = if self.view_sub == 2 { crate::tr!("Ajustes", "Settings") } else { crate::tr!("Conexão", "Connection") };
                ui.scope(|ui| {
                    quiet(ui);
                    if icon_button(ui, icon::ARROW_LEFT, &crate::tr!("Voltar para o chat", "Back to chat")).clicked() {
                        self.view_sub = 0;
                    }
                });
                ui.label(RichText::new(title).font(semibold(15.0)));
                if unread > 0 {
                    ui.label(RichText::new(crate::tr!("{unread} mensagem(ns) nova(s)", "{unread} new message(s)")).small().color(pal().live));
                }
            });
            ui.add_space(6.0);
        }
        if self.view_sub == 0 {
            self.view_chat_seen = chat_tail(&vs.chat);
        }

        match self.view_sub {
            0 => {
                card(ui, "", |ui| {
                    if !vs.has_control {
                        hint(ui, crate::i18n::t("O vídeo e o som funcionam, mas o chat e a lista da sala só aparecem quando os dois estiverem na versão nova. Peça para ele fechar e abrir o GameStream: a atualização é automática."));
                        return;
                    }
                    if let Some(msg) = chat_box(ui, &mut self.avatars, "v", &vs.chat, &vs.avatars, &mut self.chat_input) {
                        match msg.strip_prefix("react:") {
                            Some(r) => viewer::send_react(r),
                            None => viewer::send_chat(&msg),
                        }
                    }
                });
            }
            1 => {
                let avatars = &mut self.avatars;
                card(ui, "", |ui| {
                    if vs.roster.is_empty() {
                        hint(ui, crate::i18n::t("Sem chat e lista da sala. Peça para ele abrir o GameStream de novo para atualizar."));
                    }
                    for m in &vs.roster {
                        ui.horizontal(|ui| {
                            let tex = avatars.get(ui.ctx(), &format!("v:{}", m.id), vs.avatars.get(&m.id));
                            avatar_circle(ui, tex.as_ref(), &m.name, 30.0);
                            ui.label(RichText::new(&m.name).font(semibold(14.5)));
                            if m.host {
                                ui.label(RichText::new(crate::i18n::t("\u{E0F2} transmitindo")).small().color(pal().live));
                            }
                            if m.cam {
                                ui.label(RichText::new("\u{E9B2}").small()).on_hover_text(crate::i18n::t("Câmera ligada"));
                            }
                            if m.id == vs.my_id {
                                ui.label(RichText::new(crate::i18n::t("(você)")).small().color(pal().muted));
                            }
                        });
                    }
                });
                if vs.has_control {
                    self.cam_card(ui, false, vs.cam_on, vs.cam_error.clone());
                }
            }
            2 => {
                if vs.has_control {
                    card_help(ui, crate::i18n::t("\u{E6C8} Imagem"), crate::i18n::t("Ajuste de cor só na sua tela (feito pela sua placa de vídeo, sem perder qualidade)."), |ui| {
                        let host_desc = vs.host_image.describe();
                        ui.horizontal(|ui| {
                            if let Some(img) = image_combo(ui, "img_view", self.view_image, true) {
                                self.view_image = img;
                                viewer::set_image_override(img);
                            }
                            if self.view_image.is_none() {
                                hint(ui, &crate::tr!("(o transmissor escolheu: {host_desc})", "(the streamer chose: {host_desc})"));
                            }
                        });
                        if let Some(cur) = self.view_image {
                            if let Some(img) = image_sliders(ui, cur) {
                                self.view_image = Some(img);
                                viewer::set_image_override(Some(img));
                            }
                        }
                    });
                }
                card(ui, crate::i18n::t("Som"), |ui| {
                    tall(ui);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(crate::i18n::t("\u{E44A} Sincronia do som")).color(pal().muted));
                        if ui
                            .add(egui::Slider::new(&mut self.audio_delay, 0..=400).suffix(" ms").step_by(10.0))
                            .on_hover_text(crate::i18n::t("Som adiantado em relação à imagem? Atrase o som até a voz e os efeitos casarem com a imagem (vale na hora)."))
                            .changed()
                        {
                            crate::audio::set_audio_delay(self.audio_delay);
                        }
                    });
                });
                card_help(ui, &crate::tr!("\u{EAE0} Clipe", "\u{EAE0} Clip"), &crate::tr!("Ctrl+F10 salva o clipe em Gravações.", "Ctrl+F10 saves the clip to Recordings."), |ui| {
                    ui.horizontal(|ui| {
                        let mut on = crate::settings::replay();
                        if ui
                            .checkbox(&mut on, crate::tr!("Guardar os últimos 30 segundos", "Keep the last 30 seconds"))
                            .on_hover_text(crate::i18n::t("Guarda sempre os últimos 30 segundos na memória (cerca de 80 MB a 20 Mbps) para salvar uma jogada na hora."))
                            .changed()
                        {
                            crate::settings::set_replay(on);
                        }
                        let secs = crate::clip::stored_secs();
                        if on && secs > 0 {
                            hint(ui, &crate::tr!("{} s guardados", "{} s stored", secs));
                        }
                    });
                });
                card(ui, crate::i18n::t("Controles na janela de vídeo"), |ui| {
                    for (k, v) in [
                        (crate::i18n::t("Mover o mouse"), crate::i18n::t("exibe o painel de controles no canto inferior direito")),
                        (crate::i18n::t("Roda do mouse"), crate::i18n::t("zoom a partir da posição do cursor (para cima amplia, para baixo reduz)")),
                        (crate::i18n::t("Arrastar"), crate::i18n::t("com zoom ativo, desloca a imagem")),
                        (crate::i18n::t("Botão do meio"), crate::i18n::t("restaura o tamanho original")),
                        (crate::i18n::t("Duplo clique / F"), crate::i18n::t("tela cheia")),
                        ("M · 9 · 0", crate::i18n::t("silenciar · diminuir · aumentar volume")),
                        ("Ctrl+F10", &*crate::tr!("salva um clipe dos últimos 30 segundos", "saves a clip of the last 30 seconds")),
                        ("I", crate::i18n::t("fixa as estatísticas no canto da tela")),
                        ("Enter", crate::i18n::t("escrever no chat (aparece em cima do vídeo para todos)")),
                        ("1 – 6", crate::i18n::t("reações: 👍 😂 🔥 ❤ 😮 GG")),
                        (crate::i18n::t("Botão direito"), crate::i18n::t("aponta um lugar no vídeo para todos (some em 1 segundo)")),
                    ] {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(k).strong());
                            ui.label(RichText::new(v).color(pal().muted));
                        });
                    }
                });
            }
            _ => {
                let s = &vs.stats;
                card(ui, "", |ui| {
                    let h: Vec<state::Sample> = vs.history.iter().copied().collect();
                    let col = |f: fn(&state::Sample) -> f32| h.iter().map(f).collect::<Vec<f32>>();
                    let warn = warn_color();
                    ui.columns(2, |c| {
                        line_chart(&mut c[0], crate::i18n::t("Ping"), "ms", &col(|s| s.ping), pal().text, None);
                        line_chart(&mut c[1], crate::i18n::t("Perda de pacotes"), "%", &col(|s| s.loss), warn, None);
                    });
                    ui.add_space(4.0);
                    ui.columns(2, |c| {
                        line_chart(&mut c[0], crate::i18n::t("Taxa recebida"), "Mbps", &col(|s| s.mbps), pal().ok, None);
                        line_chart(&mut c[1], crate::i18n::t("FPS"), "", &col(|s| s.fps), if pal().light { Color32::from_rgb(30, 102, 245) } else { Color32::from_rgb(120, 180, 255) }, None);
                    });
                    // Indicador de áudio recebido: mostra se o som está chegando (e se está em silêncio).
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(crate::i18n::t("Áudio recebido:")).small().color(pal().muted));
                        match s.audio_db {
                            None => {
                                ui.label(RichText::new(crate::i18n::t("nenhum (o transmissor não está enviando áudio)")).small().color(warn_color()));
                            }
                            Some(db) => {
                                let level = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
                                ui.add(egui::ProgressBar::new(level).desired_width(140.0).desired_height(8.0).fill(pal().ok));
                                let txt = if db <= -60.0 { crate::i18n::t("silêncio").to_string() } else { format!("{db:.0} dB") };
                                ui.label(RichText::new(txt).small().color(pal().muted));
                            }
                        }
                    });
                    if s.audio_db.is_some_and(|db| db > -60.0) {
                        hint(ui, crate::i18n::t("Se não estiver ouvindo, confira a saída de áudio (padrão do Windows) e o volume no painel do vídeo."));
                    }
                    if vs.host_version.as_deref().is_some_and(|v| !v.is_empty() && v != crate::updater::VERSION) {
                        hint(ui, &crate::tr!("O transmissor está na versão v{}; você, na v{}.", "The streamer is on v{}; you are on v{}.", vs.host_version.clone().unwrap_or_default(), crate::updater::VERSION));
                    }
                });
            }
        }

        if ctl != *state::VIEW_CTL.lock().unwrap() {
            audio::set_volume(ctl.volume);
            audio::set_muted(ctl.muted);
        }
        self.volume = ctl.volume;
        self.muted = ctl.muted;
        *state::VIEW_CTL.lock().unwrap() = ctl;
    }

    /// Barra fixa no rodapé com o botão principal da aba atual.
    // ---------- páginas do menu lateral ----------

    /// Lista de amigos (quem você já assistiu): ao vivo primeiro. Devolve a sala em que o usuário
    /// clicou "Assistir".
    fn friends_card(&mut self, ui: &mut egui::Ui) -> Option<String> {
        let mut recent = crate::settings::recent();
        if self.recent_avatars.0.elapsed() > Duration::from_secs(5) {
            self.recent_avatars =
                (std::time::Instant::now(), recent.iter().filter_map(|r| Some((r.code.clone(), crate::settings::recent_avatar(&r.code)?))).collect());
        }
        // Quem está ao vivo/online e o que está jogando: o servidor avisa na hora (src/notify.rs).
        let rooms = crate::notify::rooms();
        recent.sort_by_key(|r| rooms.get(&r.code).map_or(2, |i| if i.live { 0 } else if i.online { 1 } else { 2 }));
        let mut connect_to: Option<String> = None;
        let (avatars, recent_av) = (&mut self.avatars, &self.recent_avatars.1);
        let help = crate::tr!(
            "Quem você já assistiu aparece aqui. Quando alguém desta lista começa a transmitir, aparece um aviso no canto da tela (dá para desligar em Ajustes). Para aparecer na lista dos seus amigos, transmita uma vez para eles.",
            "People you have watched show up here. When someone on this list starts streaming, a popup shows in the corner of the screen (you can turn it off in Settings). To show up on your friends' lists, stream to them once."
        );
        card_help(ui, &crate::tr!("Amigos", "Friends"), &help, |ui| {
            if recent.is_empty() {
                hint(ui, &crate::tr!("Ninguém por aqui ainda. Entre com o código de um amigo.", "Nobody here yet. Join with a friend's code."));
                return;
            }
            for (i, r) in recent.iter().enumerate() {
                if i > 0 {
                    ui.separator();
                }
                let info = rooms.get(&r.code);
                let live = info.is_some_and(|i| i.live);
                ui.horizontal(|ui| {
                    let tex = avatars.get(ui.ctx(), &format!("r:{}", r.code), recent_av.get(&r.code));
                    avatar_circle(ui, tex.as_ref(), &r.name, 38.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let name = if r.name.is_empty() { crate::room::display(&r.code) } else { r.name.clone() };
                        ui.label(RichText::new(name).font(semibold(15.0)))
                            .on_hover_text(format!("{}: {}", crate::i18n::t("Código da sala"), crate::room::display(&r.code)));
                        // Uma linha só: ao vivo (e o quê), online, ou quando foi a última vez.
                        match info {
                            Some(i) if i.live => {
                                let what = i.activity.as_ref().map_or_else(|| crate::tr!("Ao vivo", "Live"), |a| crate::tr!("Ao vivo  ·  {}", "Live  ·  {}", a.text));
                                dot_label(ui, RichText::new(what).small(), pal().live);
                            }
                            Some(i) if i.online => {
                                dot_label(ui, RichText::new("Online").small(), pal().ok).on_hover_text(crate::tr!(
                                    "Está com o GameStream aberto (não está transmitindo).",
                                    "Has GameStream open (not streaming)."
                                ));
                            }
                            _ => {
                                ui.label(RichText::new(ago(r.last)).small().color(pal().muted));
                            }
                        }
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Sem notícia do servidor: deixa tentar entrar assim mesmo.
                        if live || info.is_none() {
                            let (fill, text) = if live { (pal().accent, on(pal().accent)) } else { (pal().widget, pal().text) };
                            if ui
                                .add(egui::Button::new(RichText::new(crate::tr!("Assistir", "Watch")).font(semibold(14.0)).color(text)).fill(fill))
                                .on_hover_text(crate::i18n::t("Funciona enquanto a pessoa estiver transmitindo (o código da sala não muda)."))
                                .clicked()
                            {
                                connect_to = Some(r.code.clone());
                            }
                        }
                        quiet(ui);
                        ui.menu_button(RichText::new(icon::DOTS_THREE).size(18.0).color(pal().muted), |ui| {
                            if ui.button(crate::i18n::t("Remover da lista")).clicked() {
                                crate::settings::remove_recent(&r.code);
                                ui.close_menu();
                            }
                        });
                    });
                });
            }
        });
        connect_to
    }


    /// Vídeos gravados e replays salvos (a pasta escolhida em Transmitir).
    fn recordings_ui(&mut self, ui: &mut egui::Ui) {
        let dir = crate::record::display_dir();
        if self.rec_files.0.elapsed() > Duration::from_secs(3) {
            let mut files: Vec<(std::path::PathBuf, u64, u64)> = std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")))
                        .filter_map(|e| {
                            let m = e.metadata().ok()?;
                            let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
                            Some((e.path(), m.len(), t))
                        })
                        .collect()
                })
                .unwrap_or_default();
            files.sort_by(|a, b| b.2.cmp(&a.2));
            self.rec_files = (std::time::Instant::now(), files);
        }
        let help = crate::tr!(
            "Gravações, replays e clipes. Ctrl+F10 salva os últimos 30 segundos: o replay quando você transmite, o clipe quando você assiste. Para gravar ou escolher outra pasta, use Transmitir > Ajustes.",
            "Recordings, replays and clips. Ctrl+F10 saves the last 30 seconds: the replay while you stream, the clip while you watch. To record or pick another folder, use Stream > Settings."
        );
        card(ui, "", |ui| {
            // Caminho em linha própria e quebrando (um caminho longo não pode alargar a página).
            tall(ui);
            ui.horizontal(|ui| {
                info(ui, &help);
                quiet(ui);
                ui.spacing_mut().button_padding.x = 2.0;
                let path = RichText::new(format!("\u{E256} {}", dir.display())).small().color(pal().muted);
                if ui.add(egui::Button::new(path).truncate()).on_hover_text(crate::i18n::t("\u{E256} Abrir pasta")).clicked() {
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = std::process::Command::new("explorer").arg(&dir).spawn();
                }
            });
        });
        let files = self.rec_files.1.clone();
        // Miniaturas: carrega as que já existem; as que faltam são geradas em segundo plano.
        if self.thumbs_checked.elapsed() > Duration::from_secs(3) {
            self.thumbs_checked = std::time::Instant::now();
            let ctx = ui.ctx().clone();
            crate::library::fill_thumbs(files.iter().take(200).map(|f| f.0.clone()).collect(), move || ctx.request_repaint());
            for (path, ..) in files.iter().take(200) {
                if self.thumbs.get(path).is_some_and(|t| t.is_some()) {
                    continue;
                }
                let tex = std::fs::read(crate::library::thumb_path(path)).ok().and_then(|png| crate::library::decode(&png)).map(|(size, rgba)| {
                    ui.ctx().load_texture(format!("thumb-{}", path.display()), egui::ColorImage::from_rgba_unmultiplied(size, &rgba), egui::TextureOptions::LINEAR)
                });
                self.thumbs.insert(path.clone(), tex);
            }
        }
        let thumbs = &self.thumbs;
        card(ui, "", |ui| {
            if files.is_empty() {
                hint(ui, &crate::tr!("Nenhum vídeo ainda.", "No videos yet."));
                return;
            }
            for (i, (path, size, t)) in files.iter().take(200).enumerate() {
                if i > 0 {
                    ui.separator();
                }
                let meta = crate::library::meta(path).unwrap_or_default();
                let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                let replay = name.starts_with("Replay");
                let mut open = false;
                ui.scope(|ui| {
                    ui.horizontal(|ui| {
                        // Miniatura 16:9 (clique = assistir), com a duração no canto.
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(128.0, 72.0), egui::Sense::click());
                        let r = pal().radius * 0.6;
                        match thumbs.get(path) {
                            Some(Some(tex)) => {
                                egui::Image::new((tex.id(), rect.size())).rounding(r).paint_at(ui, rect);
                            }
                            _ => {
                                ui.painter().rect_filled(rect, r, pal().widget);
                                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "\u{E792}", egui::FontId::proportional(26.0), pal().muted);
                            }
                        }
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, r, Color32::from_black_alpha(90));
                            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "\u{E3D2}", egui::FontId::proportional(30.0), Color32::WHITE);
                        }
                        if let Some(s) = meta.secs {
                            let txt = if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) };
                            let g = ui.painter().layout_no_wrap(txt, egui::FontId::proportional(11.0), Color32::WHITE);
                            let br = egui::Rect::from_min_size(rect.right_bottom() - g.size() - egui::vec2(10.0, 8.0), g.size() + egui::vec2(6.0, 3.0));
                            ui.painter().rect_filled(br, 3.0, Color32::from_black_alpha(170));
                            ui.painter().galley(br.min + egui::vec2(3.0, 1.5), g, Color32::WHITE);
                        }
                        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(crate::tr!("Assistir", "Play")).clicked() {
                            open = true;
                        }

                        ui.vertical(|ui| {
                            ui.set_width((ui.available_width() - 130.0).max(120.0));
                            // O que estava sendo transmitido: o jogo, ou a janela/monitor.
                            let (icon, what) = match (&meta.game, meta.source_kind.as_str()) {
                                (Some(g), _) => ("\u{E26E}", g.clone()),
                                (None, _) if meta.from.is_some() => ("\u{EAE0}", crate::tr!("Transmissão de {}", "{}'s stream", meta.from.clone().unwrap_or_default())),
                                (None, "window") => ("\u{E5DA}", meta.source.clone()),
                                (None, "monitor") => ("\u{E32E}", meta.source.clone()),
                                _ => ("\u{E792}", name.clone()),
                            };
                            ui.add(egui::Label::new(RichText::new(format!("{icon} {what}")).font(semibold(14.5))).truncate());
                            if let Some(title) = &meta.title {
                                ui.add(egui::Label::new(RichText::new(format!("“{title}”")).small().color(pal().text)).truncate());
                            }
                            let kind = match &meta.from {
                                Some(f) => crate::tr!("Clipe de {f}", "Clip from {f}"),
                                None if replay => crate::tr!("Replay", "Replay"),
                                None => crate::tr!("Gravação", "Recording"),
                            };
                            ui.label(RichText::new(format!("{kind}  ·  {}  ·  {:.0} MB", ago(*t), *size as f64 / 1_048_576.0)).small().color(pal().muted));
                            if meta.game.is_some() && !meta.source.is_empty() {
                                ui.add(egui::Label::new(RichText::new(&meta.source).small().color(pal().muted)).truncate());
                            }
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            quiet(ui);
                            if icon_button(ui, "\u{E256}", &crate::tr!("Mostrar na pasta", "Show in folder")).clicked() {
                                use std::os::windows::process::CommandExt;
                                let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
                            }
                            if icon_button(ui, icon::PLAY, &crate::tr!("Assistir", "Play")).clicked() {
                                open = true;
                            }
                        });
                    });
                });
                if open {
                    let _ = std::process::Command::new("explorer").arg(path).spawn();
                }
                ui.add_space(4.0);
            }
        });
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui) {
        card(ui, &crate::tr!("Geral", "General"), |ui| {
            ui.horizontal(|ui| {
                ui.label(crate::i18n::t("Idioma"));
                let en = crate::settings::is_en();
                if ui.radio(!en, "Português").clicked() {
                    crate::settings::set_en(false);
                }
                if ui.radio(en, "English").clicked() {
                    crate::settings::set_en(true);
                }
            });
            let mut snd = crate::settings::sounds();
            if ui
                .checkbox(&mut snd, crate::i18n::t("\u{E0CE} Sons de aviso"))
                .on_hover_text(crate::i18n::t("Toca um som quando alguém entra ou manda mensagem"))
                .changed()
            {
                crate::settings::set_sounds(snd);
                if snd {
                    crate::sounds::play(crate::sounds::Sound::Join);
                }
            }
            let mut nl = crate::settings::notify_live();
            if ui
                .checkbox(&mut nl, crate::tr!("\u{E324} Avisar quando um amigo entrar ao vivo", "\u{E324} Notify me when a friend goes live"))
                .on_hover_text(crate::tr!(
                    "Avisa na hora, no canto da tela, quando alguém da sua lista de Amigos começa a transmitir ou te chama (com o GameStream aberto, mesmo que só na bandeja).",
                    "Shows a popup in the corner of the screen right away when someone in your Friends list starts streaming or calls you (with GameStream open, even just in the tray)."
                ))
                .changed()
            {
                crate::settings::set_notify_live(nl);
            }
            let mut to_tray = crate::settings::close_to_tray();
            if ui
                .checkbox(&mut to_tray, crate::i18n::t("\u{E4AA} Fechar deixa na bandeja"))
                .on_hover_text(crate::i18n::t("Fechar a janela deixa o GameStream perto do relógio (continua transmitindo ou assistindo). Para sair, botão direito no ícone > Sair."))
                .changed()
            {
                crate::settings::set_close_to_tray(to_tray);
            }
            let mut a = *self.autostart.get_or_insert_with(crate::settings::autostart);
            if ui
                .checkbox(&mut a, crate::i18n::t("\u{E3FE} Iniciar com o Windows"))
                .on_hover_text(crate::i18n::t("Abre o GameStream na bandeja quando você liga o PC (para ver quem está ao vivo nas salas recentes)."))
                .changed()
            {
                crate::settings::set_autostart(a);
                self.autostart = Some(a);
            }
            egui::CollapsingHeader::new(crate::i18n::t("Avançado")).id_salt("adv_settings").show(ui, |ui| {
                let mut gl = crate::settings::opengl_ui();
                if ui
                    .checkbox(&mut gl, crate::tr!("\u{E32E} Modo de compatibilidade da janela (OpenGL)", "\u{E32E} Window compatibility mode (OpenGL)"))
                    .on_hover_text(crate::tr!(
                        "Desenha a janela do GameStream com OpenGL em vez de DirectX. Use só se a janela ficar branca, preta ou piscando. Vale ao abrir o GameStream de novo.",
                        "Draws the GameStream window with OpenGL instead of DirectX. Only use it if the window turns white, black or flickers. Takes effect the next time GameStream opens."
                    ))
                    .changed()
                {
                    crate::settings::set_opengl_ui(gl);
                    state::log(crate::tr!("[interface] vale ao abrir o GameStream de novo.", "[interface] takes effect the next time GameStream opens."));
                }
            });
        });

        card(ui, &crate::tr!("Tema", "Theme"), |ui| {
            let cur = crate::settings::theme();
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(10.0, 10.0);
                for th in crate::settings::Theme::ALL {
                    if theme_swatch(ui, th, th == cur).clicked() {
                        crate::settings::set_theme(th);
                        setup_style(ui.ctx());
                    }
                }
            });
        });

        card(ui, &crate::tr!("Sobre", "About"), |ui| {
            ui.label(RichText::new(format!("GameStream v{}", crate::updater::VERSION)).font(semibold(15.0)));
            match crate::updater::UPDATE.lock().unwrap().clone() {
                crate::updater::UpdateState::Available(rel) => {
                    if ui
                        .add(egui::Button::new(RichText::new(crate::tr!("\u{E030} Atualizar para {}", "\u{E030} Update to {}", rel.tag)).strong().color(on(pal().ok))).fill(pal().ok))
                        .clicked()
                    {
                        crate::updater::apply(rel);
                    }
                }
                crate::updater::UpdateState::Downloading(tag, p) => {
                    hint(ui, &crate::tr!("Baixando {tag}... {:.0}%", "Downloading {tag}... {:.0}%", p * 100.0));
                }
                crate::updater::UpdateState::Error(e) => {
                    hint(ui, &crate::tr!("Não foi possível verificar atualizações: {e}", "Could not check for updates: {e}"));
                }
                crate::updater::UpdateState::UpToDate => {
                    hint(ui, &crate::tr!("Você está na versão mais recente (atualiza sozinho).", "You're on the latest version (updates by itself)."));
                }
                _ => {}
            }
            ui.horizontal(|ui| {
                if ui
                    .button(crate::i18n::t("\u{E23A} Abrir pasta de logs"))
                    .on_hover_text(crate::i18n::t("Registro do que o app fez (no máximo ~10 MB). Útil para mandar quando algo der errado."))
                    .clicked()
                {
                    let _ = std::fs::create_dir_all(crate::logfile::dir());
                    let _ = std::process::Command::new("explorer").arg(crate::logfile::dir()).spawn();
                }
                ui.toggle_value(&mut self.show_log, crate::tr!("\u{EAE8} Detalhes técnicos", "\u{EAE8} Technical details"));
            });
        });
    }

    fn action_bar(&mut self, ui: &mut egui::Ui) {
        match self.tab {
            Tab::Recordings | Tab::Settings => {}
            Tab::Host => {
                if self.host_running() {
                    if leave_button(ui, crate::i18n::t("\u{E46E}   Parar transmissão")).clicked() {
                        if let Some(t) = &mut self.host_task {
                            t.stop();
                        }
                    }
                } else if big_button(ui, crate::i18n::t("\u{E3D0}   Iniciar transmissão"), pal().accent).clicked() {
                    self.start_host();
                }
            }
            Tab::View => {
                if self.view_running() {
                    let connected = state::VIEW.lock().unwrap().phase == ViewPhase::Connected;
                    // Sair da sala: grande e todo vermelho (o discreto passava despercebido).
                    let (label, color) = if connected {
                        (crate::tr!("\u{E42A}   Sair da sala", "\u{E42A}   Leave room"), pal().live)
                    } else {
                        (crate::i18n::t("Cancelar").to_string(), pal().widget_hover)
                    };
                    if big_button(ui, &label, color).clicked() {
                        if let Some(t) = &mut self.view_task {
                            t.stop();
                        }
                    }
                }
            }
        }
    }
}

impl App {
    /// Teste de conexão opcional: mede o upload até o servidor de encontro e sugere o bitrate.
    fn speed_test_ui(&mut self, ui: &mut egui::Ui) {
        let Some(server) = crate::room::server() else { return };
        let result = self.speed.as_ref().map(|s| s.lock().unwrap().clone());
        ui.horizontal(|ui| {
            let running = matches!(result, Some(None));
            if ui.add_enabled(!running, egui::Button::new(crate::i18n::t("\u{E4EA} Testar conexão"))).clicked() {
                let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
                self.speed = Some(slot.clone());
                std::thread::spawn(move || {
                    let r = crate::room::speedtest(&server, 6.0).map_err(|e| format!("{e:#}"));
                    *slot.lock().unwrap() = Some(r);
                });
            }
            if running {
                ui.spinner();
                ui.label(RichText::new(crate::i18n::t("Medindo o upload (cerca de 6 segundos)...")).small().color(pal().muted));
            }
        });
        match result {
            Some(Some(Ok(mbps))) => {
                let viewers = self.friends.max(1);
                // 80% do upload, dividido pelos espectadores esperados, entre 3 e 60 Mbps.
                let suggested = ((mbps * 0.8 / viewers as f64).floor() as u32).clamp(3, 60);
                ui.label(crate::tr!(
                    "Upload medido: {:.0} Mbps. Para {} espectador(es), bitrate sugerido: {} Mbps.",
                    "Measured upload: {:.0} Mbps. For {} viewer(s), suggested bitrate: {} Mbps.",
                    mbps, viewers, suggested
                ));
                ui.horizontal(|ui| {
                    ui.label(crate::i18n::t("Espectadores esperados:"));
                    ui.add(egui::DragValue::new(&mut self.friends).range(1..=16));
                    if ui.button(crate::tr!("Usar {} Mbps", "Use {} Mbps", suggested)).clicked() {
                        self.bitrate = suggested;
                    }
                });
                hint(ui, crate::i18n::t("Medido até o servidor mais próximo; a velocidade até cada espectador pode ser menor."));
            }
            Some(Some(Err(e))) => {
                ui.label(RichText::new(crate::tr!("Não foi possível testar: {e}", "Could not run the test: {e}")).small().color(warn_color()));
            }
            _ => {}
        }
    }
}

fn bitrate_guide(ui: &mut egui::Ui, chosen: u32, friends: &mut u32) {
    egui::Grid::new("guide").striped(true).num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
        ui.strong(crate::i18n::t("Mbps"));
        ui.strong(crate::i18n::t("Qualidade esperada (HEVC)"));
        ui.end_row();
        for (r, q) in [
            ("3–5", crate::i18n::t("720p adequado; 1080p perde nitidez em movimentos rápidos")),
            ("8–10", crate::i18n::t("1080p60 boa")),
            ("15", crate::i18n::t("1080p60 muito boa (recomendado)")),
            ("20–25", crate::i18n::t("1080p excelente / 1440p60 boa / ultrawide boa")),
            ("30–40", crate::i18n::t("1440p excelente / 4K60 boa")),
            ("50–60", crate::i18n::t("4K excelente (recomendado apenas em rede local)")),
        ] {
            ui.label(r);
            ui.label(q);
            ui.end_row();
        }
    });
    ui.add_space(6.0);
    ui.label(crate::tr!("• Download mínimo por espectador: {:.0} Mbps.", "• Minimum download per viewer: {:.0} Mbps.", chosen as f64 * 1.3));
    ui.horizontal(|ui| {
        ui.label(crate::i18n::t("• Upload mínimo para"));
        ui.add(egui::DragValue::new(friends).range(1..=16));
        ui.label(crate::tr!("espectador(es): {:.0} Mbps.", "viewer(s): {:.0} Mbps.", (chosen * *friends) as f64 * 1.2));
    });
    hint(ui, crate::i18n::t("Considere a velocidade de upload medida no teste de velocidade, não a de download."));
}

impl App {
    /// Card "Câmera": ligar/desligar a sua câmera e mostrar (ou não) as dos outros.
    fn cam_card(&mut self, ui: &mut egui::Ui, hosting: bool, cam_on: bool, cam_error: Option<String>) {
        // Lista as câmeras uma vez (o FFmpeg demora ~1 s); "⟳" lista de novo.
        if self.cam_devices.lock().unwrap().is_none() {
            *self.cam_devices.lock().unwrap() = Some(Vec::new());
            let list = self.cam_devices.clone();
            std::thread::spawn(move || {
                let found = crate::updater::ffmpeg_present().map(|f| crate::cam::list(&f)).unwrap_or_default();
                *list.lock().unwrap() = Some(found);
            });
        }
        let devices = self.cam_devices.lock().unwrap().clone().unwrap_or_default();
        card_help(ui, crate::i18n::t("\u{E9B2} Câmera"), crate::i18n::t("As câmeras aparecem em janelinhas no canto da tela: arraste para mover (elas se encaixam sem ficar uma por cima da outra) e use a roda do mouse para mudar o tamanho. Botão direito: \"Desativar vídeo\" esconde a câmera daquela pessoa só para você. Cada câmera usa ~0,35 Mbps. Desligada por padrão."), |ui| {
            tall(ui);
            if cam_on {
                ui.horizontal(|ui| {
                    dot_label(ui, RichText::new(crate::i18n::t("Sua câmera está ligada")).strong(), pal().live);
                    if ui.button(crate::i18n::t("Desligar câmera")).clicked() {
                        if hosting { host::set_camera(None) } else { viewer::set_camera(None) }
                    }
                });
            } else {
                // Da direita para a esquerda: os botões primeiro e a lista de câmeras ocupa o que sobrar
                // (nunca passa da borda, seja qual for a largura do texto dos botões).
                let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 6.0);
                ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .button(crate::i18n::t("\u{E9B2} Ligar minha câmera"))
                        .clicked()
                    {
                        let dev = Some(self.cam_sel.clone());
                        if hosting { host::set_camera(dev) } else { viewer::set_camera(dev) }
                    }
                    if ui.button("\u{E094}").on_hover_text(crate::i18n::t("Procurar câmeras de novo")).clicked() {
                        *self.cam_devices.lock().unwrap() = None;
                    }
                    let label = if self.cam_sel.is_empty() { crate::i18n::t("Câmera padrão").to_string() } else { self.cam_sel.clone() };
                    egui::ComboBox::from_id_salt(if hosting { "cam_h" } else { "cam_v" })
                        .width(ui.available_width().max(80.0))
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.cam_sel, String::new(), crate::i18n::t("Câmera padrão"));
                            for d in &devices {
                                ui.selectable_value(&mut self.cam_sel, d.clone(), d);
                            }
                        });
                });
            }
            if let Some(e) = cam_error {
                ui.label(RichText::new(format!("\u{E4E0} {e}")).small().color(warn_color()));
            }
            let mut show = crate::settings::show_cams();
            if ui.checkbox(&mut show, crate::i18n::t("Mostrar as câmeras dos outros")).changed() {
                crate::settings::set_show_cams(show);
            }
            let hidden = crate::cam::hidden_list();
            if !hidden.is_empty() {
                ui.label(RichText::new(crate::i18n::t("Vídeos desativados (só para você):")).small().color(pal().muted));
                for name in hidden {
                    ui.horizontal(|ui| {
                        ui.label(format!("\u{E3DE} {name}"));
                        if ui.small_button(crate::i18n::t("Mostrar")).clicked() {
                            crate::cam::unhide(&name);
                        }
                    });
                }
            }
        });
    }

    /// Últimas escolhas da interface (sem a senha), salvas em settings.json.
    fn prefs_json(&self) -> serde_json::Value {
        let audio_sel = match &self.audio_sel {
            AudioSel::GameWindow => serde_json::json!({ "kind": "game" }),
            AudioSel::AllExceptDiscord => serde_json::json!({ "kind": "no-discord" }),
            AudioSel::DefaultOutput => serde_json::json!({ "kind": "default" }),
            AudioSel::App { name, .. } => serde_json::json!({ "kind": "app", "name": name }),
            AudioSel::Output(n) => serde_json::json!({ "kind": "output", "name": n }),
            AudioSel::Input(n) => serde_json::json!({ "kind": "input", "name": n }),
        };
        serde_json::json!({
            "tab": match self.tab {
                Tab::Host => "host",
                Tab::View => "view",
                Tab::Recordings => "recordings",
                Tab::Settings => "settings",
            },
            "source": if self.src_kind == SrcKind::Window { "window" } else { "monitor" },
            "monitor": self.monitors.get(self.sel_monitor).map(|m| m.name.clone()),
            "window": self.sel_window.as_ref().map(|(_, t)| t.clone()),
            "preview": self.preview,
            "follow_game": self.follow_game,
            "stream_title": self.stream_title,
            "audio_delay": self.audio_delay,
            "image": img_json(&self.host_image),
            "view_image": self.view_image.as_ref().map(img_json),
            "audio": self.audio,
            "audio_sel": audio_sel,
            "mic": self.mic,
            "auto_bitrate": self.auto_bitrate,
            "bitrate": self.bitrate,
            "fps": self.fps,
            "upnp": self.upnp,
            "encoder": self.encoder,
            "approval": self.approval,
            "friends": self.friends,
            "view_out": self.view_out,
            "volume": self.volume,
            "muted": self.muted,
            "cam_device": self.cam_sel,
        })
    }

    /// Restaura as últimas escolhas (o que não existir mais, como uma janela fechada, fica no padrão).
    fn load_prefs(&mut self) {
        let p = crate::settings::prefs();
        if !p.is_object() {
            return;
        }
        let b = |k: &str, d: bool| p[k].as_bool().unwrap_or(d);
        let n = |k: &str, d: u32| p[k].as_u64().map(|v| v as u32).unwrap_or(d);
        self.tab = match p["tab"].as_str() {
            // ("friends": versões antigas tinham uma página só de amigos, hoje em Assistir.)
            Some("view" | "friends") => Tab::View,
            Some("recordings") => Tab::Recordings,
            Some("settings") => Tab::Settings,
            _ => Tab::Host,
        };
        if let Some(name) = p["monitor"].as_str() {
            if let Some(i) = self.monitors.iter().position(|m| m.name == name) {
                self.sel_monitor = i;
            }
        }
        self.src_kind = SrcKind::Monitor;
        if p["source"] == "window" {
            if let Some(w) = p["window"].as_str().and_then(|t| self.windows.iter().find(|w| w.title == t)) {
                self.sel_window = Some((w.hwnd, w.title.clone()));
                self.src_kind = SrcKind::Window;
            }
        }
        self.last_src_kind = self.src_kind;
        self.preview = b("preview", self.preview);
        self.follow_game = b("follow_game", self.follow_game);
        self.stream_title = p["stream_title"].as_str().unwrap_or("").chars().take(crate::activity::MAX_LEN).collect();
        crate::activity::set_title(&self.stream_title);
        self.audio_delay = n("audio_delay", self.audio_delay).min(500);
        crate::audio::set_audio_delay(self.audio_delay);
        if p["image"].is_object() {
            self.host_image = crate::control::Image::from_json(&p["image"]);
            host::set_image(self.host_image);
        }
        self.view_image = p["view_image"].is_object().then(|| crate::control::Image::from_json(&p["view_image"]));
        viewer::set_image_override(self.view_image);
        self.audio = b("audio", self.audio);
        let name = p["audio_sel"]["name"].as_str().unwrap_or("").to_string();
        self.audio_sel = match p["audio_sel"]["kind"].as_str() {
            Some("game") if self.src_kind == SrcKind::Window => AudioSel::GameWindow,
            Some("default") => AudioSel::DefaultOutput,
            Some("app") if !name.is_empty() => AudioSel::App {
                pid: self.audio_apps.iter().find(|(_, n)| *n == name).map(|(p, _)| *p).unwrap_or(0),
                name,
            },
            Some("output") if self.out_devices.contains(&name) => AudioSel::Output(name),
            Some("input") if self.in_devices.contains(&name) => AudioSel::Input(name),
            _ if self.src_kind == SrcKind::Window => AudioSel::GameWindow,
            _ => AudioSel::AllExceptDiscord,
        };
        self.mic = p["mic"].as_str().filter(|m| self.in_devices.iter().any(|d| d == m)).map(String::from);
        self.auto_bitrate = b("auto_bitrate", self.auto_bitrate);
        self.bitrate = n("bitrate", self.bitrate).clamp(host::MIN_BITRATE, 200);
        self.fps = match n("fps", self.fps) {
            f @ (30 | 60 | 120) => f,
            _ => self.fps,
        };
        self.upnp = b("upnp", self.upnp);
        if let Some(e) = p["encoder"].as_str() {
            self.encoder = e.to_string();
        }
        self.approval = b("approval", self.approval);
        self.friends = n("friends", self.friends).clamp(1, 20);
        self.view_out = p["view_out"].as_str().filter(|d| self.out_devices.iter().any(|o| o == d)).map(String::from);
        self.volume = p["volume"].as_f64().map(|v| v as f32).unwrap_or(self.volume).clamp(0.0, 2.0);
        self.muted = b("muted", self.muted);
        self.cam_sel = p["cam_device"].as_str().unwrap_or("").to_string();
    }

    /// Grava as escolhas quando mudam (no máximo uma vez por segundo, para não gravar a cada quadro
    /// enquanto um controle deslizante é arrastado).
    fn save_prefs_if_changed(&mut self) {
        let now = self.prefs_json().to_string();
        if now == self.saved_prefs {
            self.prefs_changed = None;
            return;
        }
        let since = *self.prefs_changed.get_or_insert_with(std::time::Instant::now);
        if since.elapsed() >= Duration::from_secs(1) {
            if let Ok(v) = serde_json::from_str(&now) {
                crate::settings::set_prefs(v);
            }
            self.saved_prefs = now;
            self.prefs_changed = None;
        }
    }

    /// Atualização automática. Ao abrir: verifica (até ~6 s) e, havendo versão nova, instala e
    /// reinicia antes de mostrar o app. Com o app aberto: instala sozinho só se não houver transmissão
    /// nem conexão e o usuário estiver há 2 minutos sem mexer; senão fica o botão "Atualizar" no topo.
    /// Devolve true enquanto a tela de atualização ocupa a janela.
    fn auto_update(&mut self, ctx: &egui::Context) -> bool {
        use crate::updater::UpdateState;
        if ctx.input(|i| !i.events.is_empty() || i.pointer.is_moving()) {
            self.last_input = std::time::Instant::now();
        }
        let upd = crate::updater::UPDATE.lock().unwrap().clone();
        let idle = !self.host_running() && !self.view_running() && !self.profile_open;
        if let UpdateState::Available(rel) = &upd {
            let at_startup = self.startup.is_some();
            let quiet = idle && self.last_input.elapsed() > Duration::from_secs(120);
            let looping = crate::updater::just_updated_to().as_deref() == Some(rel.tag.as_str());
            if looping && !self.update_blocked {
                self.update_blocked = true; // não tenta de novo nesta execução; o botão continua no topo
                state::log(crate::tr!(
                    "[atualização] {} foi instalada, mas o app continua na v{}: atualização automática suspensa.",
                    "[update] {} was installed but the app is still v{}: automatic update paused.",
                    rel.tag,
                    crate::updater::VERSION
                ));
            }
            if !self.update_started && !self.update_blocked && !crate::updater::auto_update_disabled() && (at_startup || quiet) {
                self.update_started = true;
                state::log(crate::tr!("Instalando a atualização {} automaticamente...", "Installing update {} automatically...", rel.tag));
                crate::updater::apply(rel.clone());
            }
        }
        // Tela de atualização: enquanto verifica/baixa na abertura, ou durante uma instalação automática.
        let installing = self.update_started && matches!(upd, UpdateState::Available(_) | UpdateState::Downloading(..));
        let checking = self.startup.is_some_and(|t| t.elapsed() < Duration::from_secs(6))
            && matches!(upd, UpdateState::Idle | UpdateState::Checking);
        if !(installing || checking) {
            self.startup = None;
            return false;
        }
        egui::CentralPanel::default().frame(egui::Frame::none().fill(pal().bg)).show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.35);
                ui.label(RichText::new("GameStream").size(28.0).strong().color(pal().accent));
                ui.add_space(14.0);
                match &upd {
                    UpdateState::Downloading(tag, p) => {
                        ui.label(RichText::new(crate::tr!("Atualizando para {tag}...", "Updating to {tag}...")).size(16.0));
                        ui.add_space(8.0);
                        ui.add(egui::ProgressBar::new(*p).fill(pal().accent).desired_width(320.0).show_percentage());
                        ui.add_space(6.0);
                        hint(ui, crate::i18n::t("O GameStream reabre sozinho em seguida."));
                    }
                    UpdateState::Available(rel) => {
                        ui.spinner();
                        ui.label(crate::tr!("Atualizando para {}...", "Updating to {}...", rel.tag));
                    }
                    _ => {
                        ui.spinner();
                        ui.label(RichText::new(crate::i18n::t("Procurando atualizações...")).color(pal().muted));
                    }
                }
            });
        });
        true
    }

    /// Janela "Seu perfil": nome (até 24 caracteres, emojis permitidos) e foto.
    fn profile_window(&mut self, ctx: &egui::Context) {
        if !self.profile_open {
            return;
        }
        let mut open = true;
        egui::Window::new(crate::i18n::t("Seu perfil"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.horizontal(|ui| {
                    let nick = if self.nick_edit.trim().is_empty() { crate::settings::nick() } else { self.nick_edit.clone() };
                    let tex = self.avatars.get(ui.ctx(), "me", self.my_avatar.as_ref());
                    avatar_circle(ui, tex.as_ref(), &nick, 72.0);
                    ui.vertical(|ui| {
                        if ui.button(crate::i18n::t("\u{E2CA}  Escolher foto...")).clicked() {
                            let pick = rfd::FileDialog::new()
                                .set_title(crate::i18n::t("Escolha uma foto de perfil"))
                                .add_filter(crate::i18n::t("Imagens (PNG, JPG, WebP, GIF)"), &crate::avatar::EXTENSIONS)
                                .pick_file();
                            if let Some(f) = pick {
                                self.profile_msg = Some(match crate::avatar::import(&f) {
                                    Ok(()) => {
                                        self.my_avatar = crate::avatar::load();
                                        (true, crate::i18n::t("Foto atualizada.").into())
                                    }
                                    Err(e) => (false, format!("{e:#}")),
                                });
                            }
                        }
                        if self.my_avatar.is_some() && ui.button(crate::i18n::t("Remover foto")).clicked() {
                            crate::avatar::remove();
                            self.my_avatar = None;
                        }
                        hint(ui, crate::i18n::t("PNG, JPG, WebP ou GIF, até 8 MB. A foto é cortada em quadrado e reduzida para 128×128."));
                    });
                });
                ui.add_space(8.0);
                ui.label(crate::i18n::t("Nome (aparece no chat e na lista de quem está assistindo):"));
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.nick_edit)
                            .char_limit(24)
                            .hint_text(faded(&crate::settings::nick()))
                            .desired_width(300.0),
                    );
                    ui.label(RichText::new(format!("{}/24", self.nick_edit.chars().count())).small().color(pal().muted));
                });
                hint(ui, crate::i18n::t("Até 24 caracteres; pode usar emojis. Vazio = nome do usuário do Windows."));
                if let Some((ok, msg)) = &self.profile_msg {
                    ui.label(RichText::new(msg).small().color(if *ok { pal().ok } else { warn_color() }));
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new(crate::i18n::t("Salvar")).strong().color(on(pal().accent))).fill(pal().accent)).clicked() {
                        crate::settings::set_nick(&self.nick_edit);
                        self.profile_open = false;
                    }
                    hint(ui, crate::i18n::t("Vale a partir da próxima conexão ou transmissão."));
                });
            });
        if !open {
            self.profile_open = false;
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Na bandeja ninguém vê a janela: atualiza bem devagar (quase nada de processador).
        ctx.request_repaint_after(Duration::from_millis(if crate::tray::is_hidden() { 2000 } else { 250 }));
        // Para o vigia da tela (src/tray.rs) saber que a interface continua desenhando.
        crate::tray::frame_tick();
        // No primeiro quadro a janela já existe: ícones e fundo de sistema (ver polish_main_window).
        static POLISHED: std::sync::Once = std::sync::Once::new();
        POLISHED.call_once(|| crate::tray::polish_main_window(None));
        // Testes automatizados: quantos quadros a interface desenha (a cada 2 s, no log).
        if std::env::var_os("GAMESTREAM_TEST_FRAMES").is_some() {
            static FRAMES: std::sync::Mutex<(u32, Option<std::time::Instant>)> = std::sync::Mutex::new((0, None));
            let mut f = FRAMES.lock().unwrap();
            f.0 += 1;
            let since = *f.1.get_or_insert_with(std::time::Instant::now);
            if since.elapsed() >= Duration::from_secs(2) {
                crate::logfile::write(&format!("[teste] {} quadros em 2 s (bandeja: {})", f.0, crate::tray::is_hidden()));
                *f = (0, Some(std::time::Instant::now()));
            }
        }
        // Reaberto depois que a placa de vídeo reiniciou: retoma a transmissão ou a sala.
        static RECOVER: std::sync::Once = std::sync::Once::new();
        RECOVER.call_once(|| match take_recovery().as_deref() {
            Some("host") => {
                self.tab = Tab::Host;
                self.start_host();
            }
            Some(v) if v.starts_with("view:") => {
                *crate::link::PENDING.lock().unwrap() = Some(v[5..].to_string());
            }
            _ => {}
        });
        // Testes automatizados: simula a placa de vídeo reiniciando ("device lost") depois de N s.
        if let Some(secs) = std::env::var("GAMESTREAM_TEST_GPU_LOST").ok().and_then(|s| s.parse::<u64>().ok()) {
            static T: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            if T.get_or_init(std::time::Instant::now).elapsed() > Duration::from_secs(secs) {
                // A cópia reaberta não deve simular de novo nem começar outra transmissão de teste.
                std::env::remove_var("GAMESTREAM_TEST_GPU_LOST");
                std::env::remove_var("GAMESTREAM_TEST_AUTOSTART");
                panic!("Error in Queue::submit: Validation Error\n\nCaused by:\n  Parent device is lost (teste)");
            }
        }
        // Testes automatizados: abre numa linha/aba ("linha,aba da transmissão,aba de assistir"), sem cliques.
        static TEST_OPEN: std::sync::Once = std::sync::Once::new();
        TEST_OPEN.call_once(|| {
            if let Ok(v) = std::env::var("GAMESTREAM_TEST_OPEN") {
                let mut n = v.split(',').map(|s| s.trim().parse::<u8>().ok());
                self.host_row = n.next().flatten();
                self.host_sub = n.next().flatten().unwrap_or(0);
                self.view_sub = n.next().flatten().unwrap_or(0);
            }
        });
        // Testes automatizados: começa a transmitir sozinho (com as opções salvas), sem cliques.
        static TEST_AUTOSTART: std::sync::Once = std::sync::Once::new();
        if std::env::var("GAMESTREAM_TEST_AUTOSTART").as_deref() == Ok("host") {
            TEST_AUTOSTART.call_once(|| self.start_host());
        }
        match START_HIDDEN.load(std::sync::atomic::Ordering::Relaxed) {
            2 => {
                START_HIDDEN.store(1, std::sync::atomic::Ordering::Relaxed);
                ctx.request_repaint();
            }
            1 => {
                START_HIDDEN.store(0, std::sync::atomic::Ordering::Relaxed);
                crate::tray::hide_main();
            }
            _ => {}
        }
        // Fechar a janela: fica na bandeja (como o Discord), a não ser que a pessoa tenha pedido "Sair"
        // pelo menu da bandeja ou desligado a opção. Saindo de verdade: encerra a transmissão/sessão.
        if ctx.input(|i| i.viewport().close_requested()) {
            let quitting = crate::tray::QUIT.load(std::sync::atomic::Ordering::Relaxed);
            if !quitting && crate::settings::close_to_tray() && crate::tray::active() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                crate::tray::hide_main();
                if !self.tray_hint_shown {
                    self.tray_hint_shown = true;
                    state::log(crate::i18n::t("O GameStream continua aberto na bandeja (perto do relógio). Para sair, clique com o botão direito no ícone e em \"Sair\"."));
                }
                return;
            }
            if let Some(t) = self.host_task.as_mut().filter(|t| t.running()) {
                t.stop();
            }
            if let Some(t) = self.view_task.as_mut().filter(|t| t.running()) {
                t.stop();
            }
            crate::tray::remove();
        }
        if self.auto_update(ctx) {
            return;
        }
        // Link "entrar na sala": vai para Assistir e conecta (troca de sala se já estiver assistindo).
        if let Some(code) = crate::link::PENDING.lock().unwrap().take() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            // (Janela de teste automatizado: nunca toma o foco.)
            if std::env::var_os("GAMESTREAM_TEST_WINDOW").is_none() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            self.tab = Tab::View;
            if let Some(t) = self.view_task.as_mut().filter(|t| t.running()) {
                t.stop();
            }
            self.join_after_stop = Some(code);
        }
        // Saiu da sala (pelo botão ou fechando a janela do vídeo): limpa o código; para voltar, a sala já
        // está na lista de amigos.
        let phase = state::VIEW.lock().unwrap().phase;
        if self.view_running() {
            self.was_in_room |= phase == ViewPhase::Connected;
        } else if std::mem::take(&mut self.was_in_room) && phase == ViewPhase::Idle && crate::room::parse_code(&self.invite).is_some() {
            self.invite.clear();
        }
        if !self.view_running() {
            if let Some(code) = self.join_after_stop.take() {
                state::log(crate::tr!("Entrando na sala {} pelo link...", "Joining room {} from the link...", crate::room::display(&code)));
                self.invite = crate::room::display(&code);
                self.start_view();
            }
        }
        // Fechou a pré-visualização no X: vale como escolha (não reabre nesta nem nas próximas
        // transmissões); volta só pelo botão "Exibir pré-visualização" ou pela opção antes de iniciar.
        if self.host_running() && self.preview && !host::preview_wanted() {
            self.preview = false;
        }
        self.save_prefs_if_changed();


        let host_live = self.host_running();
        let view_live = self.view_running();
        // Menu lateral: Transmitir, Assistir, Gravações e, embaixo, Ajustes.
        let live_friends = crate::notify::rooms().values().filter(|i| i.live).count();
        egui::SidePanel::left("nav")
            .exact_width(60.0)
            .resizable(false)
            .show_separator_line(true)
            .frame(egui::Frame::none().fill(pal().bg).inner_margin(egui::Margin::symmetric(0.0, 10.0)))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let items = [
                    (Tab::Host, "\u{E0F2}", crate::tr!("Transmitir", "Stream"), 0),
                    (Tab::View, "\u{E58C}", crate::tr!("Assistir", "Watch"), if view_live { 0 } else { live_friends }),
                    (Tab::Recordings, "\u{E792}", crate::tr!("Gravações", "Videos"), 0),
                ];
                for (t, icon, label, badge) in items {
                    if nav_item(ui, icon, &label, self.tab == t, badge).clicked() {
                        self.tab = t;
                    }
                }
                ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
                    if nav_item(ui, "\u{E270}", &crate::tr!("Ajustes", "Settings"), self.tab == Tab::Settings, 0).clicked() {
                        self.tab = Tab::Settings;
                    }
                });
            });

        egui::TopBottomPanel::top("top")
            .show_separator_line(false)
            .frame(egui::Frame::none().fill(pal().bg).inner_margin(egui::Margin { left: 18.0, right: 18.0, top: 12.0, bottom: 8.0 }))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let page = match self.tab {
                        Tab::Host => crate::tr!("Transmitir", "Stream"),
                        Tab::View => crate::tr!("Assistir", "Watch"),
                        Tab::Recordings => crate::tr!("Gravações", "Videos"),
                        Tab::Settings => crate::tr!("Ajustes", "Settings"),
                    };
                    ui.label(RichText::new(page).font(semibold(20.0)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let nick = crate::settings::nick();
                        let tex = self.avatars.get(ui.ctx(), "me", self.my_avatar.as_ref());
                        let r = ui
                            .add(egui::Button::new(RichText::new(&nick).color(pal().muted)).frame(false))
                            .on_hover_text(crate::i18n::t("Seu perfil: nome e foto que aparecem para os outros"));
                        let a = avatar_circle(ui, tex.as_ref(), &nick, 26.0);
                        if r.clicked() || a.interact(egui::Sense::click()).clicked() {
                            self.profile_open = true;
                            self.nick_edit = crate::settings::nick_raw();
                            self.profile_msg = None;
                        }
                        let upd = crate::updater::UPDATE.lock().unwrap().clone();
                        match upd {
                            crate::updater::UpdateState::Available(rel) => {
                                // Texto curto quando a barra está apertada (não cobre as abas).
                                let label = if ui.available_width() > 260.0 {
                                    crate::tr!("\u{E030} Atualizar para {}", "\u{E030} Update to {}", rel.tag)
                                } else {
                                    format!("\u{E030} {}", rel.tag)
                                };
                                let b = egui::Button::new(RichText::new(label).color(on(pal().ok)).strong()).fill(pal().ok);
                                if ui
                                    .add(b)
                                    .on_hover_text(crate::tr!("Atualizar para {}: baixa a nova versão e reinicia o GameStream", "Update to {}: downloads the new version and restarts GameStream", rel.tag))
                                    .clicked()
                                {
                                    crate::updater::apply(rel);
                                }
                            }
                            crate::updater::UpdateState::Downloading(tag, p) => {
                                ui.label(RichText::new(crate::tr!("Baixando {tag}... {:.0}%", "Downloading {tag}... {:.0}%", p * 100.0)).small().color(pal().muted));
                            }
                            // (A versão fica em Ajustes > Sobre.)
                            _ => {}
                        }
                        // Transmitindo ou assistindo, mas em outra página: um lembrete (na própria página
                        // o estado já aparece no cabeçalho).
                        if ui.available_width() < 130.0 {
                        } else if host_live && self.tab != Tab::Host {
                            pill(ui, crate::i18n::t("AO VIVO"), pal().live);
                        } else if view_live && self.tab != Tab::View {
                            if state::VIEW.lock().unwrap().phase == ViewPhase::Connected {
                                pill(ui, crate::tr!("ASSISTINDO", "WATCHING").as_str(), pal().ok);
                            } else {
                                pill(ui, crate::i18n::t("CONECTANDO"), warn_color());
                            }
                        }
                    });
                });
            });

        if self.show_log {
            egui::TopBottomPanel::bottom("log").resizable(true).default_height(180.0).show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(crate::i18n::t("Detalhes técnicos")).strong());
                    if ui.small_button(crate::i18n::t("Copiar log")).clicked() {
                        let all = state::LOG.lock().unwrap().join("\n");
                        ui.output_mut(|o| o.copied_text = all);
                    }
                });
                egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                    for l in state::LOG.lock().unwrap().iter() {
                        ui.label(RichText::new(l).monospace().small());
                    }
                });
            });
        }

        if self.tab == Tab::Host || (self.tab == Tab::View && self.view_running()) {
            egui::TopBottomPanel::bottom("actions")
                .frame(egui::Frame::none().fill(pal().bg).inner_margin(egui::Margin::symmetric(16.0, 12.0)))
                .show(ctx, |ui| self.action_bar(ui));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(pal().bg).inner_margin(egui::Margin { left: 18.0, right: 18.0, top: 8.0, bottom: 8.0 }))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match self.tab {
                    Tab::Host => self.host_ui(ui),
                    Tab::View => self.view_ui(ui),
                    Tab::Recordings => self.recordings_ui(ui),
                    Tab::Settings => self.settings_ui(ui),
                });
            });

        self.profile_window(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(t) = &mut self.host_task {
            t.stop();
        }
        if let Some(t) = &mut self.view_task {
            t.stop();
        }
        // Dá um instante para fechar o UPnP e os players.
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// "há 5 min", "há 2 h", "há 3 dias".
fn ago(ts: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(ts);
    let d = now.saturating_sub(ts);
    if d < 60 {
        crate::i18n::t("agora").into()
    } else if d < 3600 {
        crate::tr!("há {} min", "{} min ago", d / 60)
    } else if d < 86400 {
        crate::tr!("há {} h", "{} h ago", d / 3600)
    } else if d < 2 * 86400 {
        crate::tr!("há 1 dia", "1 day ago")
    } else {
        crate::tr!("há {} dias", "{} days ago", d / 86400)
    }
}

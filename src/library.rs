//! Informações das gravações e replays para a página "Gravações": o que estava sendo transmitido
//! (o jogo, ou a janela/monitor), a duração e uma miniatura.
//!
//! Fica em %APPDATA%\GameStream (recordings.json e a pasta thumbs), não na pasta dos vídeos: a
//! pasta do usuário só tem os MP4.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        LazyLock, Mutex,
    },
};

/// O que se sabe de um vídeo.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    /// Jogo que estava na tela (se o GameStream reconheceu um).
    pub game: Option<String>,
    /// O que estava sendo transmitido: "Monitor 2 — 1920x1080" ou o título da janela.
    pub source: String,
    /// "monitor" ou "window".
    pub source_kind: String,
    /// Título da transmissão (se a pessoa escreveu um).
    pub title: Option<String>,
    /// Clipe da transmissão de outra pessoa: o nome dela.
    pub from: Option<String>,
    /// Duração em segundos (descoberta ao gerar a miniatura).
    pub secs: Option<u64>,
}

impl Meta {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "game": self.game, "source": self.source, "source_kind": self.source_kind,
            "title": self.title, "from": self.from, "secs": self.secs,
        })
    }

    fn from_json(v: &serde_json::Value) -> Meta {
        let s = |k: &str| v[k].as_str().map(String::from).filter(|s| !s.is_empty());
        Meta {
            game: s("game"),
            source: s("source").unwrap_or_default(),
            source_kind: s("source_kind").unwrap_or_default(),
            title: s("title"),
            from: s("from"),
            secs: v["secs"].as_u64(),
        }
    }
}

fn base() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_else(|_| ".".into())).join("GameStream")
}

static DB: LazyLock<Mutex<Option<HashMap<String, Meta>>>> = LazyLock::new(|| Mutex::new(None));
const MAX_ENTRIES: usize = 2000;

fn key(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn with_db<T>(f: impl FnOnce(&mut HashMap<String, Meta>) -> T) -> T {
    let mut g = DB.lock().unwrap();
    let db = g.get_or_insert_with(|| {
        std::fs::read_to_string(base().join("recordings.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), Meta::from_json(v))).collect()))
            .unwrap_or_default()
    });
    f(db)
}

fn save_db() {
    let v: serde_json::Value = with_db(|db| {
        // Guarda só os mais recentes (o nome tem a data, então a ordem alfabética serve).
        let mut keys: Vec<&String> = db.keys().collect();
        keys.sort();
        let skip = keys.len().saturating_sub(MAX_ENTRIES);
        serde_json::Value::Object(keys.into_iter().skip(skip).map(|k| (k.clone(), db[k].to_json())).collect())
    });
    let _ = std::fs::create_dir_all(base());
    let _ = std::fs::write(base().join("recordings.json"), serde_json::to_string_pretty(&v).unwrap_or_default());
}

pub fn meta(path: &Path) -> Option<Meta> {
    with_db(|db| db.get(&key(path)).cloned())
}

/// Anota o que está sendo transmitido agora para o vídeo `path` (ao começar a gravar ou salvar o replay).
pub fn remember(path: &Path) {
    let act = crate::activity::current();
    let game = act.as_ref().filter(|a| a.kind == "game").map(|a| a.text.clone());
    let title = act.as_ref().filter(|a| a.kind == "title").map(|a| a.text.clone());
    let (source, source_kind) = match crate::host::live_source() {
        Some(crate::sources::Source::Window { title, .. }) => (title, "window"),
        Some(crate::sources::Source::Monitor(i)) => {
            let label = crate::sources::monitors().into_iter().find(|m| m.idx == i).map(|m| format!("Monitor {} — {}x{}", i + 1, m.w, m.h));
            (label.unwrap_or_else(|| format!("Monitor {}", i + 1)), "monitor")
        }
        None => (String::new(), ""),
    };
    let m = Meta { game, source, source_kind: source_kind.into(), title, from: None, secs: None };
    with_db(|db| db.insert(key(path), m));
    save_db();
}

/// Anota um clipe da transmissão de `host` (o jogo ou o título que ele estava mostrando aos amigos).
pub fn remember_clip(path: &Path, host: &str, act: Option<crate::activity::Activity>) {
    let (mut game, mut title) = (None, None);
    match act {
        Some(a) if a.kind == "game" => game = Some(a.text),
        Some(a) => title = Some(a.text),
        None => {}
    }
    let from = if host.is_empty() { crate::tr!("um amigo", "a friend") } else { host.to_string() };
    with_db(|db| db.insert(key(path), Meta { game, title, from: Some(from), ..Default::default() }));
    save_db();
}

/// Arquivo da miniatura (PNG) do vídeo.
pub fn thumb_path(path: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().to_lowercase().hash(&mut h);
    // Se o arquivo mudar (outra gravação com o mesmo nome), a miniatura muda junto.
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0).hash(&mut h);
    base().join("thumbs").join(format!("{:016x}.png", h.finish()))
}

/// "Duration: 00:01:23.45" na saída do FFmpeg -> 83.
fn parse_duration(stderr: &str) -> Option<u64> {
    let d = stderr.split("Duration: ").nth(1)?.split(',').next()?.trim();
    let mut it = d.split(':');
    let (h, m, s) = (it.next()?.parse::<u64>().ok()?, it.next()?.parse::<u64>().ok()?, it.next()?.parse::<f64>().ok()?);
    Some(h * 3600 + m * 60 + s as u64)
}

/// Gera a miniatura (e descobre a duração) de um vídeo. Lento (decodifica um quadro): fora da tela.
fn make_thumb(ffmpeg: &str, path: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    let out = thumb_path(path);
    let _ = std::fs::create_dir_all(out.parent().unwrap_or(Path::new(".")));
    // Um quadro do começo (1 s; vídeos curtos: o primeiro), 320 px de largura.
    let mut secs = None;
    for at in ["1", "0"] {
        let Ok(o) = std::process::Command::new(ffmpeg)
            .args(["-hide_banner", "-y", "-ss", at, "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-vf", "scale=320:-2", "-f", "image2", "-c:v", "png"])
            .arg(&out)
            .creation_flags(0x0800_0000)
            .output()
        else {
            return false;
        };
        secs = secs.or_else(|| parse_duration(&String::from_utf8_lossy(&o.stderr)));
        if out.exists() {
            break;
        }
    }
    if let Some(s) = secs {
        with_db(|db| db.entry(key(path)).or_default().secs = Some(s));
        save_db();
    }
    out.exists()
}

static WORKING: AtomicBool = AtomicBool::new(false);
/// Vídeos em que a miniatura falhou (arquivo estragado): não tenta de novo nesta execução.
static FAILED: LazyLock<Mutex<std::collections::HashSet<PathBuf>>> = LazyLock::new(|| Mutex::new(Default::default()));

/// Gera, em segundo plano e um por vez, as miniaturas que faltam. `done` é chamado a cada uma.
pub fn fill_thumbs(videos: Vec<PathBuf>, done: impl Fn() + Send + 'static) {
    let failed = FAILED.lock().unwrap().clone();
    let missing: Vec<PathBuf> = videos.into_iter().filter(|p| !failed.contains(p) && !thumb_path(p).exists()).collect();
    if missing.is_empty() || WORKING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new()
        .name("thumbs".into())
        .spawn(move || {
            if let Some(ffmpeg) = crate::updater::ffmpeg_present() {
                for p in missing {
                    // Acabou de ser escrito (ou ainda está sendo): fica para a próxima.
                    let age = std::fs::metadata(&p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                    if age.is_some_and(|a| a.as_secs() < 4) {
                        continue;
                    }
                    // Gravação em andamento: o arquivo ainda está crescendo; fica para depois.
                    if crate::record::recording() && crate::state::host(|h| h.recording.as_ref().is_some_and(|(_, n)| p.file_name().is_some_and(|f| f.to_string_lossy() == *n))) {
                        continue;
                    }
                    if !make_thumb(&ffmpeg, &p) {
                        FAILED.lock().unwrap().insert(p);
                    }
                    done();
                }
            }
            WORKING.store(false, Ordering::SeqCst);
        })
        .ok();
}

/// Pixels RGBA de uma miniatura (PNG de até 640×360) para mostrar na interface.
pub fn decode(png: &[u8]) -> Option<([usize; 2], Vec<u8>)> {
    let mut r = image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png);
    let mut lim = image::Limits::default();
    lim.max_image_width = Some(640);
    lim.max_image_height = Some(360);
    r.limits(lim);
    let img = r.decode().ok()?.to_rgba8();
    Some(([img.width() as usize, img.height() as usize], img.into_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duracao() {
        assert_eq!(parse_duration("  Duration: 00:01:23.45, start: 0.000000, bitrate: 10 kb/s"), Some(83));
        assert_eq!(parse_duration("  Duration: 01:00:00.00, start"), Some(3600));
        assert_eq!(parse_duration("nada"), None);
    }

    #[test]
    fn meta_ida_e_volta() {
        let m = Meta { game: Some("Dota 2".into()), source: "Monitor 1 — 1920x1080".into(), source_kind: "monitor".into(), title: None, from: Some("Ana".into()), secs: Some(42) };
        assert_eq!(Meta::from_json(&m.to_json()), m);
    }
}

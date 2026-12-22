//! Clipe do que você está assistindo: os últimos 30 s da transmissão do amigo (vídeo e som), em MP4.
//!
//! O vídeo guardado é o que chegou pela rede (HEVC já comprimido), então não custa nada para a placa
//! de vídeo; o som é o que tocou. Fica só na memória até você salvar (botão, painel do vídeo ou
//! Ctrl+F10). O FFmpeg junta os dois, como no replay de quem transmite (veja record.rs).

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use bytes::Bytes;

use crate::record::{Au, AuSplitter, Muxer, REPLAY_MAX_BYTES, REPLAY_SECS};
use crate::state::log;

struct Clip {
    rt: tokio::runtime::Handle,
    /// Código da sala que você está assistindo (para saber o jogo que o amigo está jogando).
    room: Option<String>,
    split: AuSplitter,
    aus: Vec<Au>,
    video: VecDeque<Au>,
    bytes: usize,
    /// Tamanho da imagem: se mudar, recomeça (um MP4 não aceita duas resoluções).
    size: Option<(u32, u32)>,
    audio: VecDeque<(Instant, Bytes)>,
    fmt: Option<(u32, u16)>,
    /// Relógio do som: contínuo; só reajusta se escorregar mais de 300 ms (os pacotes chegam em rajadas).
    clock: Option<(Instant, u64)>,
}

static CLIP: LazyLock<Mutex<Option<Clip>>> = LazyLock::new(|| Mutex::new(None));
static SAVING: AtomicBool = AtomicBool::new(false);

fn keep() -> Duration {
    Duration::from_secs(REPLAY_SECS + 3)
}

impl Clip {
    fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.bytes = 0;
    }

    fn push_video(&mut self, data: &[u8], now: Instant) {
        self.split.push(data, now, &mut self.aus);
        for au in std::mem::take(&mut self.aus) {
            if au.key {
                let size = sps_size(&au.data);
                if size.is_some() && size != self.size {
                    self.clear();
                    self.size = size;
                }
            } else if self.video.is_empty() {
                continue; // um vídeo só pode começar num quadro-chave
            }
            self.bytes += au.data.len();
            self.video.push_back(au);
        }
        while self.video.front().is_some_and(|a| now.saturating_duration_since(a.at) > keep()) || self.bytes > REPLAY_MAX_BYTES {
            let Some(a) = self.video.pop_front() else { break };
            self.bytes -= a.data.len();
        }
    }

    fn push_audio(&mut self, pcm: Bytes, rate: u32, ch: u16, now: Instant) {
        if self.fmt != Some((rate, ch)) {
            self.fmt = Some((rate, ch));
            self.audio.clear();
            self.clock = None;
        }
        let secs = |frames: u64| Duration::from_secs_f64(frames as f64 / rate.max(1) as f64);
        let frames = (pcm.len() / (2 * ch.max(1) as usize)) as u64;
        let (base, done) = *self.clock.get_or_insert((now, 0));
        let mut at = base + secs(done + frames);
        let slack = Duration::from_millis(300);
        if at > now + slack || now > at + slack {
            self.clock = Some((now.checked_sub(secs(frames)).unwrap_or(now), 0));
            at = now;
        }
        if let Some((_, d)) = self.clock.as_mut() {
            *d += frames;
        }
        if !self.video.is_empty() {
            self.audio.push_back((at, pcm));
        }
        while self.audio.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > keep()) {
            self.audio.pop_front();
        }
    }

    /// Os quadros dos últimos 30 s, começando num quadro-chave (ou no mais antigo guardado).
    fn last(&self, now: Instant) -> Option<Vec<Au>> {
        let start = now.checked_sub(Duration::from_secs(REPLAY_SECS)).unwrap_or(now);
        let first = self.video.iter().position(|a| a.key && a.at >= start).or_else(|| self.video.iter().position(|a| a.key))?;
        let mut v: Vec<Au> = self.video.iter().skip(first).cloned().collect();
        smooth(&mut v);
        Some(v)
    }

    fn secs(&self) -> u32 {
        match (self.video.front(), self.video.back()) {
            (Some(a), Some(b)) => b.at.saturating_duration_since(a.at).as_secs().min(REPLAY_SECS) as u32,
            _ => 0,
        }
    }
}

/// Os quadros chegam pela rede em rajadas: espaça os que chegaram juntos pelo ritmo do vídeo, para o
/// movimento não engasgar no clipe. Nunca afasta um quadro mais de 150 ms de quando ele chegou (o
/// som continua casado).
fn smooth(v: &mut [Au]) {
    let Some(first) = v.first().map(|a| a.at) else { return };
    let mut per_sec: Vec<u32> = Vec::new();
    for a in v.iter() {
        let s = a.at.saturating_duration_since(first).as_secs() as usize;
        per_sec.resize(per_sec.len().max(s + 1), 0);
        per_sec[s] += 1;
    }
    per_sec.sort_unstable();
    let busy = per_sec[(per_sec.len() - 1) * 9 / 10];
    let fps = [30u32, 60, 120, 240].into_iter().find(|f| busy <= f + f / 20 + 1).unwrap_or(240);
    let gap = Duration::from_secs_f64(0.9 / fps as f64);
    let max = Duration::from_millis(150);
    let mut prev: Option<Instant> = None;
    for a in v.iter_mut() {
        let real = a.at;
        if let Some(p) = prev {
            a.at = real.max((p + gap).min(real + max)).max(p + Duration::from_millis(1));
        }
        prev = Some(a.at);
    }
}

/// Largura e altura do vídeo, lidas do SPS do HEVC (H.265, 7.3.2.2).
fn sps_size(au: &[u8]) -> Option<(u32, u32)> {
    let start = (0..au.len().saturating_sub(5)).find(|&i| au[i..i + 3] == [0, 0, 1] && (au[i + 3] >> 1) & 0x3f == 33)? + 5;
    // Tira os bytes de proteção (00 00 03) e lê bit a bit; o começo do SPS cabe em 200 bytes.
    let mut raw = Vec::with_capacity(200);
    let mut zeros = 0;
    for &b in au[start..].iter().take(200) {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        raw.push(b);
    }
    let mut pos = 0usize;
    let mut bits = |n: usize| -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = v << 1 | (*raw.get(pos / 8)? >> (7 - pos % 8) & 1) as u32;
            pos += 1;
        }
        Some(v)
    };
    fn ue(bits: &mut impl FnMut(usize) -> Option<u32>) -> Option<u32> {
        let mut n = 0;
        while bits(1)? == 0 {
            n += 1;
            if n > 24 {
                return None;
            }
        }
        Some((1u32 << n) - 1 + bits(n)?)
    }
    bits(4)?;
    let sub = bits(3)?;
    bits(1)?;
    for _ in 0..12 {
        bits(8)?; // perfil, restrições e nível
    }
    if sub > 0 {
        let flags: Vec<(u32, u32)> = (0..8).map(|_| Some((bits(1)?, bits(1)?))).collect::<Option<_>>()?;
        for (profile, level) in flags.into_iter().take(sub as usize) {
            for _ in 0..profile * 11 + level {
                bits(8)?;
            }
        }
    }
    ue(&mut bits)?;
    if ue(&mut bits)? == 3 {
        bits(1)?;
    }
    Some((ue(&mut bits)?, ue(&mut bits)?))
}

// ---------- usado pelo viewer.rs ----------

/// Começou a assistir (chamar dentro do runtime do tokio).
pub fn start() {
    *CLIP.lock().unwrap() = Some(Clip {
        rt: tokio::runtime::Handle::current(),
        room: None,
        split: AuSplitter::default(),
        aus: Vec::new(),
        video: VecDeque::new(),
        bytes: 0,
        size: None,
        audio: VecDeque::new(),
        fmt: None,
        clock: None,
    });
}

/// Parou de assistir: libera a memória (um clipe que já está sendo salvo continua).
pub fn stop() {
    *CLIP.lock().unwrap() = None;
}

/// Conexão nova (a primeira ou depois de uma queda): o pedaço de quadro que ficou pela metade não serve mais.
pub fn connected(room: Option<String>) {
    if let Some(c) = CLIP.lock().unwrap().as_mut() {
        c.room = room;
        c.split.reset();
        c.clock = None;
    }
}

/// Vídeo que chegou do transmissor.
pub fn video(data: &[u8]) {
    let on = crate::settings::replay();
    if let Some(c) = CLIP.lock().unwrap().as_mut() {
        if on {
            c.push_video(data, Instant::now());
        } else if !c.video.is_empty() {
            c.clear();
            c.split.reset();
        }
    }
}

/// Som que chegou do transmissor (PCM 16 bits).
pub fn audio(pcm: Bytes, rate: u32, ch: u16) {
    if let Some(c) = CLIP.lock().unwrap().as_mut() {
        c.push_audio(pcm, rate, ch, Instant::now());
    }
}

// ---------- usado pela interface, pelo painel do vídeo e pelo atalho ----------

/// Assistindo a uma transmissão agora.
pub fn active() -> bool {
    CLIP.lock().unwrap().is_some()
}

/// Segundos guardados.
pub fn stored_secs() -> u32 {
    CLIP.lock().unwrap().as_ref().map(|c| c.secs()).unwrap_or(0)
}

fn tell(text: String) {
    log(format!("[{}] {text}", crate::i18n::t("clipe")));
    crate::viewer::toast(&text);
}

/// Salva os últimos 30 s do que você está assistindo.
pub fn save() {
    if !crate::settings::replay() {
        tell(crate::tr!("O clipe está desligado (ligue em Assistir > Ajustes).", "Clips are off (turn them on in Watch > Settings)."));
        return;
    }
    let (rt, room, video, audio, fmt) = {
        let g = CLIP.lock().unwrap();
        let Some(c) = g.as_ref() else { return };
        let Some(v) = c.last(Instant::now()) else {
            drop(g);
            tell(crate::tr!("Ainda não há vídeo guardado; tente em alguns segundos.", "No video stored yet; try again in a few seconds."));
            return;
        };
        (c.rt.clone(), c.room.clone(), v, c.audio.iter().cloned().collect::<Vec<_>>(), c.fmt.filter(|_| !c.audio.is_empty()))
    };
    if SAVING.swap(true, Ordering::SeqCst) {
        return; // o anterior ainda está sendo salvo
    }
    tell(crate::tr!("Salvando os últimos 30 segundos...", "Saving the last 30 seconds..."));
    rt.spawn(async move {
        let r = write(room, video, audio, fmt).await;
        SAVING.store(false, Ordering::SeqCst);
        match r {
            Ok(p) => {
                log(crate::tr!("[clipe] salvo em {}", "[clip] saved to {}", p.display()));
                crate::viewer::toast(&crate::tr!("Clipe salvo em Gravações", "Clip saved to Recordings"));
                crate::sounds::play(crate::sounds::Sound::Saved);
            }
            Err(e) => tell(crate::tr!("Não foi possível salvar o clipe: {e:#}", "Could not save the clip: {e:#}")),
        }
    });
}

async fn write(room: Option<String>, video: Vec<Au>, audio: Vec<(Instant, Bytes)>, fmt: Option<(u32, u16)>) -> Result<PathBuf> {
    let host = crate::state::view(|v| v.host_name.clone());
    let activity = room.and_then(|c| crate::notify::rooms().get(&c).and_then(|r| r.activity.clone()));
    // Quem só assiste pode não ter o FFmpeg ainda.
    let ffmpeg = match crate::updater::ffmpeg_present() {
        Some(f) => f,
        None => {
            tell(crate::tr!("Baixando o FFmpeg (~90 MB) para salvar clipes. Isso acontece só uma vez.", "Downloading FFmpeg (~90 MB) to save clips. This happens only once."));
            tokio::task::spawn_blocking(crate::updater::ensure_ffmpeg).await??
        }
    };
    let path = crate::record::file_name(crate::i18n::t("Clipe"));
    let mut m = Muxer::start(&ffmpeg, &path, fmt, false)?;
    for au in &video {
        m.video(au);
    }
    // O mesmo atraso que você escolheu para o som casar com a imagem.
    let delay = Duration::from_millis(crate::audio::audio_delay() as u64);
    for (at, pcm) in &audio {
        m.audio(pcm, *at + delay);
    }
    let p = m.finish().await?;
    crate::library::remember_clip(&p, &host, activity);
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(at: Instant, key: bool) -> Au {
        Au { data: Bytes::from_static(&[0; 100]), at, key }
    }

    #[test]
    fn smooths_bursts_without_drifting() {
        let t = Instant::now();
        // 60 FPS por 10 s, chegando de 3 em 3 quadros.
        let mut v: Vec<Au> = (0..600u64).map(|i| au(t + Duration::from_micros(i / 3 * 3 * 16_667), i == 0)).collect();
        let real: Vec<Instant> = v.iter().map(|a| a.at).collect();
        smooth(&mut v);
        for w in v.windows(2) {
            assert!(w[1].at - w[0].at >= Duration::from_millis(14));
        }
        assert!(v.iter().zip(&real).all(|(a, r)| a.at >= *r && a.at - *r <= Duration::from_millis(40)));
    }

    #[test]
    fn frame_far_faster_than_estimate_stays_close() {
        let t = Instant::now();
        // Quase tudo parado (5 FPS) e um trecho curto a 240 FPS.
        let mut v: Vec<Au> = (0..100u64).map(|i| au(t + Duration::from_millis(i * 200), i == 0)).collect();
        let end = v.last().unwrap().at;
        v.extend((1..240u64).map(|i| au(end + Duration::from_micros(i * 4_167), false)));
        let real: Vec<Instant> = v.iter().map(|a| a.at).collect();
        smooth(&mut v);
        assert!(v.windows(2).all(|w| w[1].at > w[0].at));
        assert!(v.iter().zip(&real).all(|(a, r)| a.at - *r <= Duration::from_millis(160)));
    }

    #[test]
    fn reads_size_from_sps() {
        // SPS escrito bit a bit: cabeçalho, perfil Main, id 0, 4:2:0, 1920x1088.
        let mut bits = String::from("0000") + "000" + "1" + &"0".repeat(96);
        let ue = |v: u32| {
            let b = format!("{:b}", v + 1);
            "0".repeat(b.len() - 1) + &b
        };
        for v in [0, 1, 1920, 1088] {
            bits += &ue(v);
        }
        bits += "1";
        while bits.len() % 8 != 0 {
            bits.push('0');
        }
        let raw: Vec<u8> = bits.as_bytes().chunks(8).map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 2).unwrap()).collect();
        // Bytes de proteção, como no vídeo de verdade.
        let mut nal = vec![0, 0, 0, 1, 0x40, 1, 9, 0, 0, 1, 0x42, 1];
        let mut zeros = 0;
        for b in raw {
            if zeros >= 2 && b <= 3 {
                nal.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            nal.push(b);
        }
        nal.extend([0, 0, 1, 0x44, 1, 0]);
        assert_eq!(sps_size(&nal), Some((1920, 1088)));
        assert_eq!(sps_size(&[0, 0, 1, 0x26, 1, 0x80, 0, 0]), None);
    }
}

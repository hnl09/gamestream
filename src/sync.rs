//! Som e imagem juntos em quem assiste.
//!
//! A imagem passa por captura, compressão, fila do player e tela; o som, por dois buffers curtos. Cada
//! computador leva um tempo diferente, então o atraso de cada etapa é medido ao vivo: quem transmite mede a
//! compressão e o buffer do som e manda a diferença ("lag" nas estatísticas); quem assiste mede quanto cada
//! quadro demora do momento em que chega até a tela. O buffer do som (audio.rs) segue a soma.
//!
//! Também evita que a imagem fique para trás: numa tela de 59,94 Hz recebendo 60 FPS o player nunca
//! recupera uma pausa, e a fila só cresce. `Feed` pula para o quadro-chave mais novo quando isso acontece.

use std::{
    collections::VecDeque,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

/// Conta os quadros de um fluxo HEVC que chega em pedaços (o começo de um quadro pode vir partido em dois).
#[derive(Default)]
pub struct FrameCounter {
    tail: Vec<u8>,
}

impl FrameCounter {
    pub fn count(&mut self, data: &[u8]) -> u64 {
        // 6 bytes decidem: 00 00 01, cabeçalho do NAL (2) e o primeiro byte do quadro.
        const N: usize = 6;
        let old = self.tail.len();
        let mut edge = std::mem::take(&mut self.tail);
        edge.extend_from_slice(&data[..data.len().min(N - 1)]);
        let starts = |w: &[u8]| w[..3] == [0, 0, 1] && (w[3] >> 1) & 0x3f < 32 && w[5] & 0x80 != 0;
        let mut n = edge.windows(N).take(old).filter(|w| starts(w)).count();
        n += data.windows(N).filter(|w| starts(w)).count();
        if data.len() >= N - 1 {
            self.tail = data[data.len() - (N - 1)..].to_vec();
        } else {
            let from = edge.len().saturating_sub(N - 1);
            self.tail = edge.split_off(from);
        }
        n as u64
    }
}

/// Média que acompanha mudanças em poucos segundos.
#[derive(Default, Clone, Copy)]
pub struct Avg(Option<f32>);

impl Avg {
    pub fn add(&mut self, x: f32, weight: f32) {
        self.0 = Some(self.0.map_or(x, |a| a + (x - a) * weight));
    }

    pub fn get(&self) -> Option<f32> {
        self.0
    }
}

fn ms(d: Duration) -> f32 {
    d.as_secs_f32() * 1000.0
}

// ---------- quem transmite ----------

/// Tempo que cada quadro passa no encoder: o FFmpeg avisa quando ele entra, e nós vemos quando sai.
#[derive(Default)]
pub struct EncLag {
    waiting: VecDeque<(u64, Instant)>,
    out: u64,
    avg: Avg,
}

impl EncLag {
    pub fn entered(&mut self, n: u64, now: Instant) {
        self.waiting.push_back((n, now));
        if self.waiting.len() > 600 {
            self.waiting.pop_front();
        }
    }

    pub fn left(&mut self, frames: u64, now: Instant) {
        for _ in 0..frames {
            while let Some(&(n, at)) = self.waiting.front() {
                if n > self.out {
                    break;
                }
                self.waiting.pop_front();
                if n == self.out {
                    self.avg.add(ms(now.saturating_duration_since(at)), 0.03);
                }
            }
            self.out += 1;
        }
    }
}

pub static ENCODER: LazyLock<Mutex<EncLag>> = LazyLock::new(|| Mutex::new(EncLag::default()));

/// Da tela até entrar no encoder (espera do próximo quadro da captura e cópia). Medido de ponta a ponta.
const CAPTURE_MS: f32 = 14.0;
/// Do som tocar no jogo até chegar no buffer (o Windows leva uns 33 ms para entregar) mais a compressão em Opus.
const SOUND_CAPTURE_MS: f32 = 40.0;

/// Quanto a imagem sai deste PC depois do som (ms; negativo = antes). `None` = ainda sem medida.
pub fn host_lag() -> Option<i32> {
    let enc = ENCODER.lock().unwrap().avg.get()?;
    let sound = crate::audio::capture_queue_ms()?;
    Some((CAPTURE_MS + enc - sound - SOUND_CAPTURE_MS).round() as i32)
}

// ---------- quem assiste ----------

/// Transmissor sem medida (versão antiga): o normal de uma placa que não está sobrecarregada.
const DEFAULT_HOST_LAG: i32 = -45;

/// Tempo entre um quadro chegar pela rede e aparecer.
#[derive(Default)]
pub struct PlayerClock {
    count: FrameCounter,
    written: u64,
    arrived: VecDeque<(u64, Instant)>,
    avg: Avg,
    last: Option<Instant>,
    /// Quanto o player demora para aceitar cada pedaço (ms): perto de zero, a não ser quando ele espera a tela.
    blocked: Avg,
}

/// Com o player esperando a tela, os quadros que ele já deu por mostrados ainda estão na fila da placa de
/// vídeo (medido: uns 40 ms além do que ele informa, com --swapchain-depth=2).
const GPU_QUEUE: f32 = 3.7;
const GPU_QUEUE_MAX_MS: f32 = 45.0;

impl PlayerClock {
    /// Entregue ao player agora; tinha chegado em `at`.
    pub fn wrote(&mut self, data: &[u8], at: Instant) {
        for _ in 0..self.count.count(data) {
            self.arrived.push_back((self.written, at));
            self.written += 1;
        }
        while self.arrived.len() > 1200 {
            self.arrived.pop_front();
        }
    }

    /// O player levou `took` para aceitar um pedaço.
    pub fn accepted(&mut self, took: Duration) {
        self.blocked.add(ms(took).min(20.0), 0.01);
    }

    /// O player está mostrando o quadro `n` (contado desde que abriu).
    pub fn shown(&mut self, n: u64, now: Instant) {
        while self.arrived.front().is_some_and(|(i, _)| *i < n) {
            self.arrived.pop_front();
        }
        let Some(&(i, at)) = self.arrived.front() else { return };
        let lag = ms(now.saturating_duration_since(at));
        // Imagem parada (nada novo chegando) não é atraso.
        if i == n && lag < 3000.0 && self.arrived.len() > 1 {
            self.avg.add(lag, 0.05);
            self.last = Some(now);
        }
    }

    pub fn lag(&self, now: Instant) -> Option<f32> {
        self.last.filter(|t| now.saturating_duration_since(*t) < Duration::from_secs(5))?;
        let gpu = (self.blocked.get().unwrap_or(0.0) * GPU_QUEUE).min(GPU_QUEUE_MAX_MS);
        self.avg.get().map(|a| a + gpu)
    }
}

/// Quanto o som deve levar, de quando chega até sair na caixa, para casar com a imagem.
pub fn sound_target(host_lag: Option<i32>, player_ms: f32, fps: u32) -> f32 {
    // A pergunta ao player cai, em média, no meio do tempo em que o quadro fica na tela.
    let half = 500.0 / fps.clamp(15, 240) as f32;
    (host_lag.unwrap_or(DEFAULT_HOST_LAG) as f32 + player_ms - half).clamp(0.0, 600.0)
}

/// Fila entre a rede e o player.
#[derive(Default)]
pub struct Feed {
    q: VecDeque<(Instant, Vec<u8>)>,
    skipped: u64,
}

/// Imagem esperando há mais que isso quando chega um quadro-chave: pula para ele.
const LATE: Duration = Duration::from_millis(45);

impl Feed {
    /// `key` = onde começa um quadro-chave neste pedaço.
    pub fn push(&mut self, mut data: Vec<u8>, key: Option<usize>, now: Instant) {
        if let (Some(k), Some((at, _))) = (key, self.q.front()) {
            if now.saturating_duration_since(*at) >= LATE {
                let mut c = FrameCounter::default();
                self.skipped += self.q.iter().map(|(_, d)| c.count(d)).sum::<u64>();
                self.q.clear();
                data.drain(..k);
            }
        }
        self.q.push_back((now, data));
    }

    pub fn pop(&mut self) -> Option<(Instant, Vec<u8>)> {
        self.q.pop_front()
    }

    /// Quadros pulados desde a última pergunta.
    pub fn take_skipped(&mut self) -> u64 {
        std::mem::take(&mut self.skipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(key: bool, size: usize) -> Vec<u8> {
        let mut d = if key { vec![0, 0, 0, 1, 0x40, 1, 7, 0, 0, 1, 0x26, 1, 0x80] } else { vec![0, 0, 0, 1, 0x02, 1, 0xd0] };
        d.resize(size, 0x55);
        d
    }

    #[test]
    fn counts_frames_in_any_pieces() {
        let all: Vec<u8> = (0..20).flat_map(|i| frame(i % 5 == 0, 40 + i)).collect();
        for size in [1, 2, 3, 5, 6, 7, 11, 64, 5000] {
            let mut c = FrameCounter::default();
            assert_eq!(all.chunks(size).map(|p| c.count(p)).sum::<u64>(), 20, "pedaços de {size}");
        }
    }

    #[test]
    fn measures_the_encoder() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let mut e = EncLag::default();
        for i in 0..200u64 {
            e.entered(i, at(i * 16));
            if i >= 3 {
                e.left(1, at(i * 16 + 2)); // sai três quadros depois
            }
        }
        assert!((e.avg.get().unwrap() - 50.0).abs() < 1.0);
    }

    #[test]
    fn skips_only_when_the_picture_is_late() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let mut f = Feed::default();
        // Fila curta: um quadro-chave não descarta nada.
        f.push(frame(false, 50), None, at(0));
        f.push(frame(true, 50), Some(0), at(16));
        assert_eq!((f.q.len(), f.take_skipped()), (2, 0));
        // Player parado: a fila cresce até o próximo quadro-chave, que passa na frente (sem o resto do anterior).
        for i in 2..30 {
            f.push(frame(false, 50), None, at(i * 16));
        }
        let mut d = vec![0x55; 9];
        d.extend(frame(true, 50));
        f.push(d, Some(9), at(500));
        assert_eq!((f.q.len(), f.take_skipped()), (1, 30));
        assert_eq!(f.pop().unwrap().1, frame(true, 50));
    }

    #[test]
    fn measures_the_player_and_follows_the_picture() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let mut c = PlayerClock::default();
        for i in 0..300u64 {
            c.wrote(&frame(false, 50), at(i * 16));
            if i >= 5 {
                c.shown(i - 5, at(i * 16));
            }
        }
        let now = at(300 * 16);
        assert!((c.lag(now).unwrap() - 80.0).abs() < 1.0);
        assert_eq!(c.lag(now + Duration::from_secs(6)), None);
        // Player esperando a tela: conta também a fila da placa de vídeo.
        (0..500).for_each(|_| c.accepted(Duration::from_millis(16)));
        assert!((c.lag(now).unwrap() - 80.0 - GPU_QUEUE_MAX_MS).abs() < 1.0);
        // Mais atraso em quem transmite ou no player: mais espera do som. Nunca passa do limite.
        assert!(sound_target(Some(40), 80.0, 60) > sound_target(Some(0), 80.0, 60) + 39.0);
        assert_eq!(sound_target(Some(-200), 20.0, 60), 0.0);
        assert_eq!(sound_target(Some(900), 80.0, 60), 600.0);
    }
}

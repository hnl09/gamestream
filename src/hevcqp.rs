//! Lê, do vídeo HEVC que sai do encoder, o nível de compressão (QP) de cada quadro-chave e percebe
//! quando o encoder travou na qualidade mínima.
//!
//! Visto numa placa AMD com um jogo muito escuro: com o alvo em 10 Mbps, o encoder mandou 0,2 Mbps no
//! pior QP por 1 a 2 minutos, a cada ~5 minutos (imagem toda quadriculada, com a internet perfeita).
//! Um encoder saudável só usa QP alto quando falta bitrate; QP alto com bitrate sobrando é defeito, e
//! reiniciar o FFmpeg zera o controle de taxa dele.

/// Lê bits de um NAL (já sem os bytes 0x03 de proteção).
struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn u(&mut self, n: usize) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            let byte = *self.b.get(self.pos / 8)?;
            v = v << 1 | (byte >> (7 - self.pos % 8) & 1) as u32;
            self.pos += 1;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1) as u32 + self.u(zeros)?)
    }
    fn se(&mut self) -> Option<i32> {
        let v = self.ue()? as i64;
        Some(if v % 2 == 1 { (v + 1) / 2 } else { -(v / 2) } as i32)
    }
}

/// O que o SPS diz e interessa para achar o QP: (chroma_format_idc, planos separados, SAO ligado).
fn parse_sps(b: &[u8]) -> Option<(u32, bool, bool)> {
    let mut r = Bits { b, pos: 16 };
    r.u(4)?;
    let sub = r.u(3)? as usize;
    r.u(1)?;
    r.pos += 96; // perfil e nível gerais
    if sub > 0 {
        let mut present = Vec::new();
        for i in 0..8 {
            let f = (r.u(1)?, r.u(1)?);
            if i < sub {
                present.push(f);
            }
        }
        for (profile, level) in present {
            r.pos += (profile * 88 + level * 8) as usize;
        }
    }
    r.ue()?;
    let chroma = r.ue()?;
    let separate = chroma == 3 && r.u(1)? == 1;
    r.ue()?;
    r.ue()?;
    if r.u(1)? == 1 {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    for _ in 0..3 {
        r.ue()?; // profundidade de cor (2) e tamanho do contador de quadros
    }
    let from = if r.u(1)? == 1 { 0 } else { sub };
    for _ in from..=sub {
        for _ in 0..3 {
            r.ue()?;
        }
    }
    for _ in 0..6 {
        r.ue()?; // tamanhos e profundidades dos blocos
    }
    if r.u(1)? == 1 && r.u(1)? == 1 {
        return None; // listas de escala próprias: os encoders daqui não usam
    }
    r.u(1)?;
    Some((chroma, separate, r.u(1)? == 1))
}

/// Do PPS: (tem pic_output_flag, bits extras no cabeçalho da fatia, QP inicial).
fn parse_pps(b: &[u8]) -> Option<(bool, usize, i32)> {
    let mut r = Bits { b, pos: 16 };
    r.ue()?;
    r.ue()?;
    r.u(1)?;
    let output = r.u(1)? == 1;
    let extra = r.u(3)? as usize;
    r.u(2)?;
    r.ue()?;
    r.ue()?;
    Some((output, extra, 26 + r.se()?))
}

/// QP do quadro-chave (IDR) a partir do cabeçalho da primeira fatia.
fn parse_idr(b: &[u8], sps: (u32, bool, bool), pps: (bool, usize, i32)) -> Option<i32> {
    let mut r = Bits { b, pos: 16 };
    if r.u(1)? == 0 {
        return None; // não é a primeira fatia do quadro
    }
    r.u(1)?;
    r.ue()?;
    r.u(pps.1)?;
    if r.ue()? != 2 {
        return None;
    }
    if pps.0 {
        r.u(1)?;
    }
    if sps.1 {
        r.u(2)?;
    }
    if sps.2 {
        r.u(1)?;
        if sps.0 != 0 && !sps.1 {
            r.u(1)?;
        }
    }
    Some(pps.2 + r.se()?)
}

/// Acompanha o vídeo em pedaços de qualquer tamanho e devolve o QP de cada quadro-chave.
#[derive(Default)]
pub struct KeyQp {
    zeros: usize,
    /// NAL sendo copiado (só o começo dos que interessam), já sem os bytes de proteção.
    nal: Option<Vec<u8>>,
    sps: Option<(u32, bool, bool)>,
    pps: Option<(bool, usize, i32)>,
}

impl KeyQp {
    pub fn feed(&mut self, data: &[u8], mut found: impl FnMut(i32)) {
        for &b in data {
            if b == 1 && self.zeros >= 2 {
                self.zeros = 0;
                self.end(&mut found);
                self.nal = Some(Vec::with_capacity(64));
                continue;
            }
            let escape = b == 3 && self.zeros >= 2;
            self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
            let Some(n) = self.nal.as_mut() else { continue };
            if !escape {
                n.push(b);
            }
            let limit = match n[0] >> 1 & 63 {
                19 | 20 => 32,
                33 | 34 => 512,
                _ => {
                    self.nal = None;
                    continue;
                }
            };
            if n.len() >= limit {
                self.end(&mut found);
            }
        }
    }

    fn end(&mut self, found: &mut impl FnMut(i32)) {
        let Some(n) = self.nal.take() else { return };
        match n.first().map(|t| t >> 1 & 63) {
            Some(33) => self.sps = parse_sps(&n),
            Some(34) => self.pps = parse_pps(&n),
            Some(19 | 20) => {
                if let (Some(s), Some(p)) = (self.sps, self.pps) {
                    if let Some(qp) = parse_idr(&n, s, p) {
                        found(qp);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Vigia do encoder: avisa quando ele fica travado na qualidade mínima com bitrate sobrando.
pub struct StuckWatch {
    qp: KeyQp,
    target_bps: f64,
    bytes: u64,
    since: std::time::Instant,
    bad: u32,
}

/// Quadros-chave ruins seguidos (1 por segundo) para considerar travado.
const BAD_KEYS: u32 = 3;
const BAD_QP: i32 = 40;

impl StuckWatch {
    pub fn new(target_mbps: u32) -> Self {
        StuckWatch { qp: KeyQp::default(), target_bps: target_mbps as f64 * 1e6, bytes: 0, since: std::time::Instant::now(), bad: 0 }
    }

    /// `Some(Mbps atual)` quando travou.
    pub fn feed(&mut self, data: &[u8]) -> Option<f64> {
        self.feed_at(data, std::time::Instant::now())
    }

    fn feed_at(&mut self, data: &[u8], now: std::time::Instant) -> Option<f64> {
        self.bytes += data.len() as u64;
        let mut key = None;
        self.qp.feed(data, |q| key = Some(q));
        let qp = key?;
        let secs = now.duration_since(self.since).as_secs_f64();
        if secs < 0.3 {
            return None; // quadros-chave colados (início ou troca de cena): espera juntar vídeo
        }
        let bps = self.bytes as f64 * 8.0 / secs;
        (self.bytes, self.since) = (0, now);
        self.bad = if qp >= BAD_QP && bps < self.target_bps * 0.4 { self.bad + 1 } else { 0 };
        (self.bad >= BAD_KEYS).then_some(bps / 1e6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn nals(list: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for h in list {
            v.extend([0, 0, 0, 1]);
            v.extend((0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()));
        }
        v.extend([0, 0, 0, 1, 0x46, 1, 0x50]);
        v
    }

    // Cabeçalhos reais: transmissão travada e normal (AMD), e x265.
    const AMD_SPS: &str = "420101016000000300b000000300000300baa003c0801107cbcb92429512e3ff000100014408000003000800000300f620";
    const AMD_PPS: &str = "4401e0f3c04c90";
    const X265: [&str; 3] = [
        "42010101600000030090000003000003003fa005020171f2e595952930bc05a020000003002000000303c1",
        "4401c073c189",
        "2801ac2d182e0d23844870cb",
    ];

    fn qps(data: &[u8], chunk: usize) -> Vec<i32> {
        let (mut k, mut out) = (KeyQp::default(), Vec::new());
        for c in data.chunks(chunk) {
            k.feed(c, |q| out.push(q));
        }
        out
    }

    #[test]
    fn reads_key_frame_qp() {
        for chunk in [1, 7, 4096] {
            assert_eq!(qps(&nals(&[AMD_SPS, AMD_PPS, "2801ac1940b0effa079229b2"]), chunk), [51]);
            assert_eq!(qps(&nals(&[AMD_SPS, AMD_PPS, "2801ac44c49b65cc31620d5f"]), chunk), [30]);
            assert_eq!(qps(&nals(&X265), chunk), [37]);
        }
        assert!(qps(&[0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x28, 1, 0xac], 3).is_empty());
    }

    /// Alimenta um quadro-chave por segundo, com `kb` de vídeo; devolve em que segundo acusou.
    fn watch(idr: &str, kb: usize) -> Option<u32> {
        let mut w = StuckWatch::new(10);
        let t0 = Instant::now();
        w.since = t0;
        (1..=10).find(|s| {
            let mut d = vec![0xff; kb * 1024];
            d.extend(nals(&[AMD_SPS, AMD_PPS, idr]));
            w.feed_at(&d, t0 + Duration::from_secs(*s as u64)).is_some()
        })
    }

    #[test]
    fn detects_only_a_stuck_encoder() {
        let (bad, good) = ("2801ac1940b0effa079229b2", "2801ac44c49b65cc31620d5f");
        assert_eq!(watch(bad, 30), Some(3)); // 0,2 Mbps no pior QP: travado
        assert_eq!(watch(bad, 1200), None); // cena pesada usando todo o bitrate: normal
        assert_eq!(watch(good, 30), None); // tela parada, com imagem boa: normal
    }
}

//! Identidades já conhecidas: na primeira conexão com uma sala, guarda a impressão digital inteira de quem
//! transmite; nas próximas, só aceita a mesma.
//!
//! O código da sala (6 letras) é um resumo curto da identidade: com esforço dá para fabricar outra que gere o
//! mesmo código. Quem formata o PC ganha uma identidade nova e também um código novo, então o mesmo código com
//! outra identidade nunca é normal. Também usado no app Android.

use std::{io, path::Path};

/// Salas lembradas (as mais antigas saem primeiro).
const MAX: usize = 1000;

fn hex(fp: &[u8; 32]) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

/// Uma sala por linha: "KX792B <64 dígitos hexadecimais>". Linhas estragadas são ignoradas.
fn load(file: &Path) -> io::Result<Vec<(String, String)>> {
    let text = match std::fs::read(file) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(text
        .lines()
        .filter_map(|l| l.trim().split_once(' '))
        .filter(|(c, h)| c.len() == 6 && h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|(c, h)| (c.to_string(), h.to_ascii_lowercase()))
        .collect())
}

/// `false` = já conhecemos essa sala com outra identidade. Sala nova é aceita.
pub fn accepts(file: &Path, code: &str, fp: &[u8; 32]) -> bool {
    let known = load(file).unwrap_or_default();
    known.iter().find(|(c, _)| c == code).is_none_or(|(_, h)| *h == hex(fp))
}

/// Guarda a identidade de uma sala nova (a de uma sala conhecida nunca é trocada).
pub fn remember(file: &Path, code: &str, fp: &[u8; 32]) -> io::Result<()> {
    let mut known = load(file)?;
    if known.iter().any(|(c, _)| c == code) {
        return Ok(());
    }
    known.push((code.to_string(), hex(fp)));
    let skip = known.len().saturating_sub(MAX);
    let text: String = known[skip..].iter().map(|(c, h)| format!("{c} {h}\n")).collect();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Grava ao lado e troca: uma queda de energia no meio não perde a lista.
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_each_host_by_the_full_identity() {
        let file = std::env::temp_dir().join(format!("gs-pins-{}", std::process::id())).join("known-hosts");
        let (joao, fake, tarik) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        // Primeira vez: aceita e guarda.
        assert!(accepts(&file, "KX792B", &joao));
        remember(&file, "KX792B", &joao).unwrap();
        assert!(accepts(&file, "KX792B", &joao));
        // Mesmo código, outra identidade: recusa, e não dá para trocar a guardada.
        assert!(!accepts(&file, "KX792B", &fake));
        remember(&file, "KX792B", &fake).unwrap();
        assert!(accepts(&file, "KX792B", &joao) && !accepts(&file, "KX792B", &fake));
        // Um byte diferente já basta.
        let mut close = joao;
        close[31] ^= 1;
        assert!(!accepts(&file, "KX792B", &close));
        // Outra sala não interfere; linhas estragadas são ignoradas sem perder as boas.
        std::fs::write(&file, format!("lixo\nABCDEF 123\n{}", std::fs::read_to_string(&file).unwrap())).unwrap();
        remember(&file, "ABC234", &tarik).unwrap();
        assert!(accepts(&file, "ABC234", &tarik) && !accepts(&file, "KX792B", &fake) && accepts(&file, "ABCDEF", &fake));
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn list_stays_small() {
        let file = std::env::temp_dir().join(format!("gs-pins-max-{}", std::process::id())).join("known-hosts");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let many: String = (0..MAX).map(|i| format!("{i:06} {}\n", hex(&[7; 32]))).collect();
        std::fs::write(&file, many).unwrap();
        remember(&file, "KX792B", &[1; 32]).unwrap();
        let known = load(&file).unwrap();
        assert_eq!((known.len(), known[0].0.as_str(), known[MAX - 1].0.as_str()), (MAX, "000001", "KX792B"));
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}

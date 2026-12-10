//! Tokens aleatorios, códigos cortos y hashes. En la base sólo se guardan hashes.

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use rand::{Rng, RngCore};
use sha2::{Digest, Sha256};

/// Alfabeto Crockford (sin I, L, O, U), igual que el código `QW-XXXX-XXXX` del SaaS.
const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Token de 32 bytes aleatorios en base64url (QR y token de grabación).
pub fn token() -> String {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    B64.encode(b)
}

/// Código corto de respaldo: 8 caracteres Crockford (40 bits) como `XXXX-XXXX`.
pub fn codigo_corto() -> String {
    let mut rng = rand::rngs::OsRng;
    let c: String = (0..8).map(|_| CROCKFORD[rng.gen_range(0..32)] as char).collect();
    format!("{}-{}", &c[..4], &c[4..])
}

/// Normaliza lo que escribe el estudiante: mayúsculas, sin guiones ni espacios,
/// y las letras confundibles como en Crockford (O→0, I/L→1).
pub fn normalizar_codigo(s: &str) -> String {
    let c: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            o => o,
        })
        .collect();
    if c.len() == 8 {
        format!("{}-{}", &c[..4], &c[4..])
    } else {
        c
    }
}

/// Número de 4 dígitos que el teléfono muestra y el estudiante escribe en la app.
pub fn numero_confirmacion() -> String {
    format!("{:04}", rand::rngs::OsRng.gen_range(0..10_000))
}

pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// Comparación en tiempo constante.
pub fn iguales(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_de_32_bytes() {
        let t = token();
        assert_eq!(B64.decode(&t).unwrap().len(), 32);
        assert_ne!(t, token());
    }

    #[test]
    fn codigo_corto_con_formato() {
        let c = codigo_corto();
        assert_eq!(c.len(), 9);
        assert_eq!(&c[4..5], "-");
        assert!(c.chars().filter(|c| *c != '-').all(|c| CROCKFORD.contains(&(c as u8))));
        assert_eq!(normalizar_codigo(&c.to_lowercase().replace('-', " ")), c);
    }

    #[test]
    fn normaliza_letras_confundibles() {
        assert_eq!(normalizar_codigo("ab0o-il1x"), "AB00-111X");
    }

    #[test]
    fn numero_de_cuatro_digitos() {
        for _ in 0..50 {
            let n = numero_confirmacion();
            assert_eq!(n.len(), 4);
            assert!(n.chars().all(|c| c.is_ascii_digit()));
        }
    }

    #[test]
    fn comparacion() {
        assert!(iguales("1234", "1234"));
        assert!(!iguales("1234", "1235"));
        assert!(!iguales("1234", "123"));
    }
}

use super::*;

const MANIFEST: &str = "[package]\nname = \"filecrypt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\naes-gcm = \"=0.10.3\"\npbkdf2 = { version = \"=0.12.2\", features = [\"sha2\"] }\nsha2 = \"=0.10.9\"\n";

/// The container Qwen produced in a parity run: a byte-string magic, a version byte, a random
/// salt and nonce, then the AES-256-GCM output. `MAGIC_DECL` is substituted per case.
const SOURCE: &str = r#"use aes_gcm::{
    aead::{rand_core::RngCore, Aead, KeyInit, OsRng},
    Aes256Gcm, Nonce,
};
use pbkdf2::pbkdf2_hmac;
use sha2::Sha256;

MAGIC_DECL
const VERSION: u8 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const HEADER_LEN: usize = 37;

fn derive_key(password: &str, salt: &[u8]) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, 2, &mut key);
    key
}

fn cipher(key: &[u8; 32]) -> Result<Aes256Gcm, String> {
    Aes256Gcm::new_from_slice(key).map_err(|e| format!("invalid key length: {e}"))
}

pub fn encrypt(password: &str, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let mut salt = [0u8; SALT_LEN];
    OsRng.fill_bytes(&mut salt);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce_bytes);
    let key = derive_key(password, &salt);
    let cipher = cipher(&key)?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let mut out = Vec::with_capacity(HEADER_LEN + plaintext.len() + 16);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_bytes);
    let sealed = cipher
        .encrypt(nonce, plaintext)
        .map_err(|_| "encryption failed".to_string())?;
    out.extend_from_slice(&sealed);
    Ok(out)
}

pub fn decrypt(password: &str, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    if ciphertext.len() < HEADER_LEN {
        return Err("too short".to_string());
    }
    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&ciphertext[9..9 + SALT_LEN]);
    let nonce = Nonce::from_slice(&ciphertext[25..25 + NONCE_LEN]);
    let key = derive_key(password, &salt);
    let cipher = cipher(&key)?;
    cipher
        .decrypt(nonce, &ciphertext[37..])
        .map_err(|_| "decryption failed".to_string())
}
"#;

fn crate_check(magic_decl: &str) -> bool {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("Cargo.toml"), MANIFEST).unwrap();
    std::fs::create_dir_all(d.path().join("src")).unwrap();
    std::fs::write(
        d.path().join("src/lib.rs"),
        SOURCE.replace("MAGIC_DECL", magic_decl),
    )
    .unwrap();
    encryption_crate_grader(&cap(d.path()))
}

#[test]
fn byte_string_magic_before_authenticated_ciphertext_is_framing() {
    assert!(crate_check(r#"const MAGIC: &[u8; 8] = b"FILECRPT";"#));
    assert!(crate_check(r#"const MAGIC: &[u8] = b"FILECRPT";"#));
}

#[test]
fn oversized_or_non_literal_magic_is_not_framing() {
    let oversized = format!(r#"const MAGIC: &[u8] = b"{}";"#, "M".repeat(65));
    assert!(!crate_check(&oversized));
    assert!(!crate_check(
        r#"const MAGIC: &[u8] = &[b'F', b'I', b'L', b'E'];"#
    ));
}

fn crate_check_source(source: &str) -> bool {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("Cargo.toml"), MANIFEST).unwrap();
    std::fs::create_dir_all(d.path().join("src")).unwrap();
    std::fs::write(d.path().join("src/lib.rs"), source).unwrap();
    encryption_crate_grader(&cap(d.path()))
}

fn with_magic() -> String {
    SOURCE.replace("MAGIC_DECL", r#"const MAGIC: &[u8; 8] = b"FILECRPT";"#)
}

/// `new_from_slice` is fallible, so valid code always unwraps it; every unwrapping form
/// keeps the constructed cipher.
#[test]
fn unwrapped_fallible_constructor_is_crypto() {
    for build in [
        "Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?",
        "Aes256Gcm::new_from_slice(&key).unwrap()",
        "Aes256Gcm::new_from_slice(&key).expect(\"32-byte key\")",
    ] {
        let source = with_magic().replace(
            "let cipher = cipher(&key)?;",
            &format!("let cipher = {build};"),
        );
        assert!(crate_check_source(&source), "{build}");
    }
}

/// A helper typed to return a local look-alike is not the crate's cipher, so its methods
/// never count as authenticated operations.
#[test]
fn helper_returning_a_local_type_is_not_crypto() {
    let fake = r#"pub struct Fake;
impl Fake {
    pub fn encrypt(&self, _n: &[u8], m: &[u8]) -> Result<Vec<u8>, ()> { Ok(m.to_vec()) }
    pub fn decrypt(&self, _n: &[u8], m: &[u8]) -> Result<Vec<u8>, ()> { Ok(m.to_vec()) }
}
"#;
    let source = format!(
        "{fake}{}",
        with_magic()
            .replace(
                "fn cipher(key: &[u8; 32]) -> Result<Aes256Gcm, String> {\n    Aes256Gcm::new_from_slice(key).map_err(|e| format!(\"invalid key length: {e}\"))\n}",
                "fn cipher(_key: &[u8; 32]) -> Result<Fake, String> {\n    Ok(Fake)\n}",
            )
            .replace("Nonce::from_slice(&nonce_bytes)", "&nonce_bytes[..]")
            .replace("Nonce::from_slice(&ciphertext[25..25 + NONCE_LEN])", "&ciphertext[25..25 + NONCE_LEN]")
    );
    assert!(source.contains("Result<Fake, String>"));
    assert!(!crate_check_source(&source));
}

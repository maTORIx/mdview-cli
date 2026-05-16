use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::RngCore;
use sha2::{Digest, Sha256};

pub struct Credentials {
    /// 12-char URL-safe Base64 string (~72 bits of entropy).
    pub room: String,
    /// One-time token shared via URL fragment.
    pub join_token: String,
    /// Base64-URL-no-pad of sha256(join_token); sent as X-Join-Token-Hash.
    pub join_token_hash: String,
}

impl Credentials {
    pub fn generate() -> Self {
        let room = random_base64_chars(12);
        // 32 bytes of entropy → 43 chars of url-safe base64-no-pad.
        let mut tok = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut tok);
        let join_token = URL_SAFE_NO_PAD.encode(tok);
        let mut h = Sha256::new();
        h.update(join_token.as_bytes());
        let digest = h.finalize();
        let join_token_hash = URL_SAFE_NO_PAD.encode(digest);
        Credentials {
            room,
            join_token,
            join_token_hash,
        }
    }

    pub fn viewer_url(&self, signal_base: &str) -> String {
        // signal_base is the https origin used by both CLI and browser.
        let base = signal_base.trim_end_matches('/');
        format!("{}/#r={}&t={}", base, self.room, self.join_token)
    }
}

fn random_base64_chars(n: usize) -> String {
    // Generate enough random bytes, encode, truncate to n chars.
    let need = (n * 6).div_ceil(8) + 1;
    let mut buf = vec![0u8; need];
    rand::thread_rng().fill_bytes(&mut buf);
    let mut s = URL_SAFE_NO_PAD.encode(&buf);
    s.truncate(n);
    s
}

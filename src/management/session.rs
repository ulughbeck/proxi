use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

const SESSION_LIMIT: usize = 128;
const SESSION_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Default)]
pub(super) struct Sessions(Mutex<HashMap<[u8; 32], Session>>);

struct Session {
    expires: Instant,
    password_digest: [u8; 32],
}

impl Sessions {
    pub(super) fn create(&self, password_digest: [u8; 32]) -> String {
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let key = digest(token.as_bytes());
        let expires = Instant::now() + SESSION_LIFETIME;
        let mut sessions = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, session| session.expires > Instant::now());
        if sessions.len() >= SESSION_LIMIT
            && let Some(oldest) = sessions.iter().min_by_key(|(_, session)| session.expires).map(|(key, _)| *key)
        {
            sessions.remove(&oldest);
        }
        sessions.insert(key, Session { expires, password_digest });
        token
    }

    pub(super) fn contains(&self, token: &str, password_digest: [u8; 32]) -> bool {
        let key = digest(token.as_bytes());
        let now = Instant::now();
        let mut sessions = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|_, session| session.expires > now);
        sessions.get(&key).is_some_and(|session| constant_time_equal(&session.password_digest, &password_digest))
    }

    pub(super) fn remove(&self, token: &str) {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&digest(token.as_bytes()));
    }
}

pub(super) fn password_digest(password: &str) -> [u8; 32] {
    digest(password.as_bytes())
}

pub(super) fn constant_time_equal(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter().zip(right).fold(0u8, |difference, (a, b)| difference | (a ^ b)) == 0
}

fn digest(value: &[u8]) -> [u8; 32] {
    Sha256::digest(value).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expired_session_is_rejected_and_removed() {
        let sessions = Sessions::default();
        let password = password_digest("test-password");
        let token = sessions.create(password);
        assert!(sessions.contains(&token, password));
        let key = digest(token.as_bytes());
        sessions.0.lock().unwrap().get_mut(&key).unwrap().expires = Instant::now() - Duration::from_secs(1);
        assert!(!sessions.contains(&token, password));
        assert!(!sessions.0.lock().unwrap().contains_key(&key));
    }
}

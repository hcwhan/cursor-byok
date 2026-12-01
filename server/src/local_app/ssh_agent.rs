//! Prepares a credentialed reverse proxy for a remote Grok Build Agent Host.

use axum::http::HeaderValue;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;

pub(super) const REMOTE_PORT: u16 = 26510;

pub(super) fn authorization(secret: &str) -> HeaderValue {
    let mut header = HeaderValue::from_str(&format!(
        "Basic {}",
        STANDARD.encode(format!("byok:{secret}"))
    ))
    .expect("ASCII credential");
    header.set_sensitive(true);
    header
}

#[derive(serde::Deserialize, Serialize)]
pub(super) struct Binding {
    pub port: u16,
    pub secret: String,
}

impl Binding {
    pub fn load(path: &std::path::Path) -> crate::Result<Option<Self>> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let binding: Self = serde_json::from_slice(&bytes)?;
                if binding.port == 0
                    || binding.secret.len() != 32
                    || !binding.secret.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(crate::Error::Config(
                        "invalid saved SSH proxy binding".into(),
                    ));
                }
                Ok(Some(binding))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(&self, path: &std::path::Path) -> crate::Result<()> {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(path.parent().expect("managed path"))?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

#[derive(Clone, Serialize)]
pub struct SshAgentSetup {
    pub forward: String,
    pub shell_setup: String,
    pub ca_pem: String,
}

pub(super) fn setup(port: u16, secret: &str, ca_pem: String) -> SshAgentSetup {
    let proxy = format!("http://byok:{secret}@127.0.0.1:{REMOTE_PORT}");
    // Only the SSH connection that creates the reverse forward opts into this environment.
    let shell_setup = format!("if [ \"${{LC_BYOK_SSH_AGENT:-}}\" = 1 ]; then\n  export HTTPS_PROXY='{proxy}' https_proxy='{proxy}'\n  export HTTP_PROXY='{proxy}' http_proxy='{proxy}'\n  export NODE_EXTRA_CA_CERTS=\"$HOME/.grok/byok-ssh-ca.crt\"\n  export NODE_USE_ENV_PROXY=1\nfi");
    let forward = format!("RemoteForward 127.0.0.1:{REMOTE_PORT} 127.0.0.1:{port}\nSetEnv LC_BYOK_SSH_AGENT=1\nExitOnForwardFailure yes");
    SshAgentSetup {
        forward,
        shell_setup,
        ca_pem,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restoring_a_binding_keeps_the_port_and_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("binding.json");
        assert!(Binding::load(&path).unwrap().is_none());
        let secret = uuid::Uuid::new_v4().simple().to_string();
        Binding {
            port: 57106,
            secret: secret.clone(),
        }
        .save(&path)
        .unwrap();
        let restored = Binding::load(&path).unwrap().unwrap();
        assert_eq!(restored.port, 57106);
        assert_eq!(authorization(&restored.secret), authorization(&secret));
    }

    #[test]
    fn ssh_setup_uses_reverse_loopback_and_only_opts_in_marked_login_shells() {
        let setup = setup(49321, "test-secret", "public cert".into());
        assert!(setup.forward.contains("127.0.0.1:26510 127.0.0.1:49321"));
        assert!(setup.forward.contains("SetEnv LC_BYOK_SSH_AGENT=1"));
        assert!(setup
            .shell_setup
            .starts_with("if [ \"${LC_BYOK_SSH_AGENT:-}\" = 1 ]"));
        assert!(setup
            .shell_setup
            .contains("byok:test-secret@127.0.0.1:26510"));
        assert!(setup.shell_setup.contains("export NODE_USE_ENV_PROXY=1"));
        assert_eq!(setup.ca_pem, "public cert");
    }
}

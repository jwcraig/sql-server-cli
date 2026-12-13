use anyhow::{Result, anyhow};

use crate::config::ConnectionSettings;

pub fn build_config(settings: &ConnectionSettings) -> Result<tiberius::Config> {
    let mut config = tiberius::Config::new();
    // Keep sscli's connect and login deadline. Its query deadline covers the
    // entire request and sends Attention, including during result reads.
    config.handshake_timeout(None);
    config.command_timeout(None);
    config.host(&settings.server);
    config.port(settings.port);
    config.database(&settings.database);

    match (&settings.user, &settings.password) {
        (Some(user), Some(pass)) => {
            config.authentication(tiberius::AuthMethod::sql_server(user, pass));
        }
        (Some(user), None) => {
            return Err(anyhow!(
                "Password is required for SQL authentication (user: {})",
                user
            ));
        }
        _ => {}
    }

    if settings.encrypt {
        config.encryption(tiberius::EncryptionLevel::Required);
    } else {
        config.encryption(tiberius::EncryptionLevel::NotSupported);
    }

    if settings.trust_cert {
        config.trust_cert();
    }

    Ok(config)
}

pub fn build_ado_string(settings: &ConnectionSettings) -> String {
    let mut parts = vec![
        format!("Server={},{}", settings.server, settings.port),
        format!("Database={}", settings.database),
    ];

    if let Some(user) = &settings.user {
        parts.push(format!("User ID={}", user));
    }
    if let Some(password) = &settings.password {
        parts.push(format!("Password={}", password));
    }
    if settings.encrypt {
        parts.push("Encrypt=true".to_string());
    } else {
        parts.push("Encrypt=false".to_string());
    }
    if settings.trust_cert {
        parts.push("TrustServerCertificate=true".to_string());
    }
    parts.push(format!("Connection Timeout={}", settings.timeout_ms / 1000));
    parts.join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_timeouts_leave_deadlines_to_sscli() {
        let config = build_config(&ConnectionSettings::default()).expect("build config");
        assert_eq!(config.get_handshake_timeout(), None);
        assert_eq!(config.get_command_timeout(), None);
    }

    #[test]
    fn builds_ado_string() {
        let settings = ConnectionSettings {
            server: "db.example".to_string(),
            port: 1444,
            database: "main".to_string(),
            user: Some("sa".to_string()),
            password: Some("secret".to_string()),
            ..ConnectionSettings::default()
        };

        let ado = build_ado_string(&settings);
        assert!(ado.contains("Server=db.example,1444"));
        assert!(ado.contains("Database=main"));
        assert!(ado.contains("User ID=sa"));
        assert!(ado.contains("Password=secret"));
        assert!(ado.contains("Encrypt=true"));
        assert!(ado.contains("TrustServerCertificate=true"));
    }
}
